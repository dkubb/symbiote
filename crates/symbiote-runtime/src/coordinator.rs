//! Steppable `Runtime` `Coordinator` wiring kernel, scheduler, and injectable effect ports.

use core::fmt;
use core::hash::{Hash, Hasher};
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::PatternCatalog;
use symbiote_context::{Context, ContextError, ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{Accepted, EventId, ProducerId, Proposal, Refusal};
use symbiote_kernel::{
    CapabilityId, Command, CompositeEntryRejectionReason, ExecutionView, Fact, FailureKind, JobId,
    JobPhase, KernelError, KernelToken, ReadyTransition, RetrySafetyEvidence, SessionId,
    UnmatchedDataToken,
};
use symbiote_petri::{GuardTag, PortKind, TransitionBody, WorkflowNet};
use symbiote_scheduler::{
    AdmissionCount, BlockedCounts, CausalFifoRanker, CreatedJobCount, Ranker, SchedulerPolicy,
    SessionDisposition, plan_submissions,
};

use crate::domain::{
    JobReportSeq, SessionBinding, SessionOriginDigest, SessionRunSalt, TickKind, TickMode,
    WorkerReportDigest, WorkerSessionError,
};
use crate::env::{EnvError, RuntimeEnv};
use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogStore, ExpansionProposalIdentity,
    NoopContextSink, StoreError,
};
#[cfg(feature = "serde")]
use crate::file_store::{DurableContextStore, FileContextLog};
use crate::worker::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};

mod persisted {
    use core::hash::Hash;

    use symbiote_context::{ContextItemBytes, ContextStore, EffectiveInput};
    use symbiote_event_log::{Accepted, EventId, Proposal, Refusal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, ExecutionView, Fact, JobId, KernelError,
    };

    use crate::coordinator::RuntimeError;
    use crate::domain::JobReportSeq;
    use crate::event_store::{AcceptedReportMetadata, EventLogStore};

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
        pub(super) const fn with_max_events(store: S, max_events: usize) -> Self {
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

    pub(super) enum PersistedOutcome {
        Accepted(Accepted<Fact>),
        Refused { id: EventId, refusal: Refusal<KernelError> },
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum PersistErrorOrigin {
        AcceptedJobSucceeded,
        AcceptedCompositeEntered,
        Other,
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
            self.apply_and_persist_with_origin(proposal, contexts, None).map_err(|(err, _)| err)
        }

        pub(super) fn apply_and_persist_with_origin<
            Item: Clone + Eq + Hash + ContextItemBytes,
            Diag,
        >(
            &mut self,
            proposal: Proposal<Command, Diag>,
            contexts: &ContextStore<Item>,
            metadata: Option<&AcceptedReportMetadata>,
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
                        let reason = refusal.to_string();
                        let cursor = metadata.and_then(|meta| meta.job_report_cursor);
                        store
                            .persist_rejected_with_cursor(rejected_id, &reason, cursor)
                            .map_err(RuntimeError::Store)
                    }
                })
                .map_err(|err| (err, origin))
                .map(|outcome| match outcome {
                    Ok(accepted) => PersistedOutcome::Accepted(accepted),
                    Err(refusal) => PersistedOutcome::Refused { id: event_id, refusal },
                })
        }

        pub(super) fn persist_job_report_cursor(
            &mut self,
            job: JobId,
            next_expected: JobReportSeq,
        ) -> Result<(), RuntimeError> {
            self.store.persist_job_report_cursor(job, next_expected).map_err(RuntimeError::Store)
        }
    }
}

use persisted::{PersistErrorOrigin, PersistedOutcome, PersistedState};

/// Canonical [`ProducerId`] used by [`Coordinator`] for coordinator-originated proposals.
pub const COORDINATOR_PRODUCER: ProducerId = ProducerId::const_new::<1>();

/// Canonical [`ProducerId`] used by [`Coordinator`] when admitting polled [`WorkerReport`]s.
pub const WORKER_PRODUCER: ProducerId = ProducerId::const_new::<2>();

/// Maximum permitted byte length of diagnostic detail persisted for a late worker notification.
pub const MAX_LATE_NOTIFICATION_DETAIL_BYTES: usize = 4096;

/// Maximum capped terminal-job [`WorkerReport::LateNotification`] reports acknowledged
/// and dropped in a single [`Coordinator::tick`] before yielding to non-report progress.
pub const MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK: usize = 1024;

/// Typed runtime error returned by [`Coordinator`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// Persistence error from [`EventLogStore`].
    Store(StoreError),
    /// Dispatch rejection from [`WorkerPort`].
    Worker(WorkerError),
    /// Bounded identifier exhaustion from [`RuntimeEnv`].
    Env(EnvError),
    /// Pure kernel replay or effective-input derivation error.
    Kernel(KernelError),
    /// Direct coordinator [`Command`] refused by the kernel.
    Refused {
        /// Permanently consumed [`EventId`] of the refused proposal.
        id: EventId,
        /// Typed causal or domain [`Refusal`].
        refusal: Refusal<KernelError>,
    },
    /// Bounded [`Context`] join or interning error.
    Context(ContextError),
    /// Loaded [`crate::EventLogSnapshot`] listed the same [`EventId`] as both accepted and rejected.
    SnapshotConflict(EventId),
    /// Recovered [`ContextStore`] is missing a [`ContextId`] referenced by the replayed `EventLog`.
    IncompleteContextRecovery(ContextId),
    /// `EventLog` reached its maximum event capacity before admitting a new proposal.
    EventLogCapacityExceeded,
    /// A rejected worker dispatch must be flushed via [`Coordinator::tick`] before issuing direct mutations.
    PendingDispatchFailure(JobId),
    /// A buffered [`WorkerReport`] must be flushed via [`Coordinator::tick`] before mutating a `Job` lifecycle.
    PendingWorkerReport(JobId),
    /// [`WorkerPort::job_ownership`] still reports [`crate::WorkerJobOwnership::Owned`] for this `Job`.
    WorkerStillOwnsJob(JobId),
    /// Attached [`WorkerPort`] is bound to a different `Session` than this [`Coordinator`].
    WorkerSessionMismatch {
        /// Durable [`SessionBinding`] expected by this [`Coordinator`], or `None` if unstarted.
        expected: Option<SessionBinding>,
        /// Durable [`SessionBinding`] already bound on the attached [`WorkerPort`].
        actual: SessionBinding,
    },
    /// Attached unbound [`WorkerPort`] already holds dispatched, queued, in-flight, or buffered work.
    DirtyUnboundWorker {
        /// Durable [`SessionBinding`] expected by this [`Coordinator`], or `None` if unstarted.
        expected: Option<SessionBinding>,
    },
    /// Attempted fresh [`Coordinator::start_session`] against a non-empty [`EventLogStore`].
    StoreNotEmpty,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => write!(f, "event log store error: {err}"),
            Self::Worker(err) => write!(f, "worker port error: {err}"),
            Self::Env(err) => write!(f, "runtime environment error: {err}"),
            Self::Kernel(err) => write!(f, "kernel error: {err}"),
            Self::Refused { id, refusal } => {
                write!(f, "proposal {id} refused by kernel: {refusal}")
            }
            Self::Context(err) => write!(f, "context store error: {err}"),
            Self::SnapshotConflict(id) => {
                write!(f, "event log snapshot lists {id} in both accepted and rejected sets")
            }
            Self::IncompleteContextRecovery(id) => {
                write!(f, "recovered context store is missing referenced context {id}")
            }
            Self::EventLogCapacityExceeded => write!(f, "event log capacity exceeded"),
            Self::PendingDispatchFailure(job) => write!(
                f,
                "pending dispatch failure for job {} must be flushed via tick before direct commands",
                job.as_u64()
            ),
            Self::PendingWorkerReport(job) => write!(
                f,
                "pending worker report for job {} must be flushed via tick before mutating job lifecycle",
                job.as_u64()
            ),
            Self::WorkerStillOwnsJob(job) => {
                write!(f, "worker still owns job {} and cannot mark in doubt or retry", job.as_u64())
            }
            Self::WorkerSessionMismatch { expected: Some(expected), actual } => {
                write!(f, "worker port is bound to {actual}, expected {expected}")
            }
            Self::WorkerSessionMismatch { expected: None, actual } => write!(
                f,
                "worker port is already bound to {actual}, expected an unbound worker for an unstarted session"
            ),
            Self::DirtyUnboundWorker { expected: Some(expected) } => write!(
                f,
                "unbound worker port already holds retained work and cannot bind to {expected}"
            ),
            Self::DirtyUnboundWorker { expected: None } => f.write_str(
                "unbound worker port already holds retained work and cannot attach to an unstarted session",
            ),
            Self::StoreNotEmpty => {
                write!(
                    f,
                    "event log store already contains persisted history; use Coordinator::recover"
                )
            }
        }
    }
}

impl core::error::Error for RuntimeError {}

/// Exact observable outcome of one deterministic [`Coordinator::tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    /// One domain [`Fact`] was admitted to the `EventLog` and persisted.
    Progressed(Accepted<Fact>),
    /// A polled [`WorkerReport`] was refused by the kernel and its [`EventId`] was persisted as rejected.
    ReportRefused {
        /// Permanently consumed [`EventId`] of the refused worker report.
        id: EventId,
        /// Human-readable refusal reason recorded in [`EventLogStore`].
        reason: String,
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
}

impl<Item> PendingWorkerReport<Item> {
    const fn new(report: WorkerReport<Item>, seq: Option<JobReportSeq>) -> Self {
        Self { report, seq, event_id: None, worker_mutated: false }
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

/// Thin steppable `Runtime` `Coordinator` connecting `ExecutionState`, `Scheduler`, and five ports.
///
/// Contains zero Tokio, network, or filesystem I/O; every effect flows through
/// `EventLogStore`, `PatternCatalog`, `WorkerPort`, and `RuntimeEnv`.
#[derive(Debug)]
pub struct Coordinator<Item, S, P, W, E, R = CausalFifoRanker, C = NoopContextSink> {
    persisted: PersistedState<S>,
    catalog: P,
    worker: W,
    env: E,
    policy: SchedulerPolicy<R>,
    contexts: ContextStore<Item>,
    context_sink: C,
    pending_report: Option<PendingWorkerReport<Item>>,
    pending_dispatch_failure: Option<JobId>,
    recovered_jobs: BTreeSet<JobId>,
    session_binding: Option<SessionBinding>,
    run_salt: Option<SessionRunSalt>,
    needs_cancel_redelivery: bool,
    persisted_report_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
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

impl<Item, S, P, W, E, R, C> Coordinator<Item, S, P, W, E, R, C> {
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
        Self {
            persisted: PersistedState::new(store),
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_sink,
            pending_report: None,
            pending_dispatch_failure: None,
            recovered_jobs: BTreeSet::new(),
            session_binding: None,
            run_salt: None,
            needs_cancel_redelivery: false,
            persisted_report_metadata: BTreeMap::new(),
        }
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
        if self.session_binding.is_some() || self.persisted.view().session_id().is_some() {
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

impl<Item, S, P, W, E, R, C> Coordinator<Item, S, P, W, E, R, C>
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
        let expected = derive_session_binding(state.view(), contexts);
        check_worker_binding_compatible(worker, expected)?;
        Ok(expected)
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
        let session_binding = derive_session_binding(persisted.view(), &contexts);
        if let Err(err) = verify_or_bind_worker(&mut worker, session_binding) {
            return Err((worker, err));
        }
        let run_salt = persisted.view().run_salt();
        env.advance_past_state(&persisted.view());
        let recovered_jobs = collect_recovered_active_jobs(persisted.view());
        redeliver_outstanding_cancels(persisted.view(), &mut worker);
        restore_worker_report_cursors(&persisted, &mut worker);
        let empty_metadata = BTreeMap::new();
        let pending_report = match reconcile_persisted_unacknowledged_report(
            &mut persisted,
            &catalog,
            &contexts,
            &empty_metadata,
            &mut worker,
        ) {
            Ok(UnackedReconcileOutcome::RetainedUnresolved { report, seq }) => {
                Some(PendingWorkerReport::new(report, seq))
            }
            Ok(
                UnackedReconcileOutcome::None
                | UnackedReconcileOutcome::AcknowledgedPersisted
                | UnackedReconcileOutcome::DroppedCapped,
            ) => None,
            Err(err) => return Err((worker, err)),
        };
        Ok(Self {
            persisted,
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_sink,
            pending_report,
            pending_dispatch_failure: None,
            recovered_jobs,
            session_binding,
            run_salt,
            needs_cancel_redelivery: false,
            persisted_report_metadata: BTreeMap::new(),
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

    fn intern_and_persist_context(
        &mut self,
        context: Context<Item>,
    ) -> Result<ContextId, RuntimeError>
    where
        C: ContextStoreSink<Item>,
    {
        let sink = &mut self.context_sink;
        let id = self
            .contexts
            .intern_with_persist(context, |id, ctx| sink.persist_context(id, ctx))
            .map_err(RuntimeError::Store)?
            .map_err(RuntimeError::Context)?;
        if let Some(stored) = self.contexts.get(id) {
            self.context_sink.ensure_persisted(id, stored).map_err(RuntimeError::Store)?;
        }
        Ok(id)
    }

    /// Start a new `Session`, interning `initial_context`, persisting [`Fact::SessionStarted`],
    /// and binding [`WorkerPort`] to the resulting durable [`SessionBinding`].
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
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        self.ensure_direct_command_ready()?;
        self.persisted.ensure_empty_store_for_fresh_start()?;
        let run_salt = self.run_salt;
        let accepted =
            self.intern_and_persist_context(initial_context).and_then(|initial_context_id| {
                self.apply_coordinator_command(Command::StartSession {
                    session,
                    workflow,
                    initial_context_id,
                    entry_outcome,
                    run_salt,
                })
            })?;
        self.session_binding = derive_session_binding(self.persisted.view(), &self.contexts);
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        Ok(accepted)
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
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        self.ensure_direct_command_ready()?;
        self.apply_coordinator_command(Command::RequestCancel { job })
            .inspect(|accepted| self.worker.send_cancel_with_token(job, accepted.id()))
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
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        self.ensure_direct_command_ready()?;
        if self.worker.job_ownership(job).is_owned() {
            return Err(RuntimeError::WorkerStillOwnsJob(job));
        }
        let accepted = self.apply_coordinator_command(Command::MarkInDoubt { job })?;
        let _ = self.recovered_jobs.remove(&job);
        Ok(accepted)
    }

    /// Resolve an unowned `InDoubt` `Job` with an active cancellation request into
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
    /// [`JobPhase::InDoubt`], or has no active cancellation request, or ID allocation,
    /// kernel admission, or persistence fails.
    pub fn resolve_in_doubt_cancelled(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        self.ensure_direct_command_ready()?;
        if self.worker.job_ownership(job).is_owned() {
            return Err(RuntimeError::WorkerStillOwnsJob(job));
        }
        let Some(record) = self.persisted.view().job(job) else {
            return Err(RuntimeError::Kernel(KernelError::UnknownJob(job)));
        };
        if record.phase != JobPhase::InDoubt {
            return Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                job,
                phase: record.phase,
            }));
        }
        if !record.cancel_requested {
            return Err(RuntimeError::Kernel(KernelError::CancelNotRequested(job)));
        }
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
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        self.ensure_direct_command_ready()?;
        if self.worker.job_ownership(job).is_owned() {
            return Err(RuntimeError::WorkerStillOwnsJob(job));
        }
        self.apply_coordinator_command(Command::RecordRetryEvidence { job, evidence })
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
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
        self.ensure_direct_command_ready()?;
        if self.worker.job_ownership(superseded).is_owned() {
            return Err(RuntimeError::WorkerStillOwnsJob(superseded));
        }
        self.env.next_job_id().map_err(RuntimeError::Env).and_then(|replacement| {
            self.apply_coordinator_command(Command::RetryJob {
                superseded,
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
        if let Some(pending) = self.pending_report.as_ref() {
            return Err(RuntimeError::PendingWorkerReport(pending.report.job_id()));
        }
        if let Some(report) = self.worker.unacknowledged_report() {
            return Err(RuntimeError::PendingWorkerReport(report.job_id()));
        }
        Ok(())
    }

    fn ensure_event_log_capacity(&self) -> Result<(), RuntimeError> {
        let log = self.persisted.view().event_log();
        if log.len() >= log.max_events() {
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
                        PersistedOutcome::Accepted(accepted) => Ok(accepted),
                        PersistedOutcome::Refused {
                            refusal: Refusal::CapacityExceeded, ..
                        } => Err(RuntimeError::EventLogCapacityExceeded),
                        PersistedOutcome::Refused { id, refusal } => {
                            Err(RuntimeError::Refused { id, refusal })
                        }
                    }
                })
            },
        )
    }
}

impl<Item, S, P, W, E, R, C> Coordinator<Item, S, P, W, E, R, C>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    R: Ranker,
    C: ContextStoreSink<Item>,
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
    ///    [`Command::ReportFailure`] with [`FailureKind::Cancelled`] (`CancelObserved`).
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
    /// derivation, or worker dispatch fails.
    pub fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
        match self.tick_before_submission()? {
            Some(outcome) => Ok(outcome),
            None => self.schedule_or_diagnose(),
        }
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
    /// derivation, or worker binding validation fails.
    pub fn tick_drain_only(&mut self) -> Result<TickOutcome, RuntimeError> {
        match self.tick_before_submission()? {
            Some(outcome) => Ok(outcome),
            None => Ok(self.diagnose_without_mutation()),
        }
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
        verify_or_bind_worker(&mut self.worker, self.session_binding)?;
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
            if self.pending_report.is_none()
                && let Some(polled) = self.worker.poll_durable_report().map(normalize_worker_report)
            {
                let seq = self.worker.unacknowledged_report_seq();
                self.pending_report = Some(PendingWorkerReport::new(polled, seq));
            }
            let Some(pending) = self.pending_report.as_mut() else {
                break;
            };
            if is_capped_droppable_report(self.persisted.view(), &pending.report) {
                persist_consumed_cursor(&mut self.persisted, &pending.report, pending.seq)?;
                if let Some(completed) = self.pending_report.take() {
                    self.acknowledge_pending_report(&completed);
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
                continue;
            }
            let report_job = pending.report.job_id();
            let log = self.persisted.view().event_log();
            if log.len() >= log.max_events() {
                return Err(RuntimeError::EventLogCapacityExceeded);
            }
            let command = translate_worker_report(
                &self.persisted,
                &self.catalog,
                &mut self.contexts,
                &mut self.context_sink,
                self.worker.requires_cancel_token(),
                &pending.report,
            )?;
            let event_id = pending.ensure_event_id(&mut self.env)?;
            return self.admit_pending_worker_command(report_job, event_id, command).map(Some);
        }

        if !skip_orphan_sweep && let Some((job, command)) = self.next_unowned_recovered_job() {
            let accepted = self.apply_coordinator_command(command)?;
            let _ = self.recovered_jobs.remove(&job);
            return Ok(Some(TickOutcome::Progressed(accepted)));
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
        if let Some(pending) = self.pending_report.as_mut() {
            pending.worker_mutated = true;
        }
        redeliver_outstanding_cancels(self.persisted.view(), &mut self.worker);
        restore_worker_report_cursors(&self.persisted, &mut self.worker);
        let dropped = match reconcile_persisted_unacknowledged_report(
            &mut self.persisted,
            &self.catalog,
            &self.contexts,
            &self.persisted_report_metadata,
            &mut self.worker,
        )? {
            UnackedReconcileOutcome::DroppedCapped => 1,
            UnackedReconcileOutcome::RetainedUnresolved { report, seq } => {
                if self.pending_report.is_none() {
                    self.pending_report = Some(PendingWorkerReport::new(report, seq));
                }
                0
            }
            UnackedReconcileOutcome::None | UnackedReconcileOutcome::AcknowledgedPersisted => 0,
        };
        for job in collect_cancel_observed_jobs(self.persisted.view()) {
            let _ = self.recovered_jobs.insert(job);
        }
        self.needs_cancel_redelivery = false;
        Ok(dropped)
    }

    fn next_unowned_recovered_job(&mut self) -> Option<(JobId, Command)> {
        let view = self.persisted.view();
        self.recovered_jobs.retain(|job| recovered_reconcile_command(view, *job).is_some());
        self.recovered_jobs.iter().copied().find_map(|job| {
            if self.worker.job_ownership(job).is_owned() {
                None
            } else {
                recovered_reconcile_command(view, job).map(|cmd| (job, cmd))
            }
        })
    }

    fn admit_pending_worker_command(
        &mut self,
        report_job: JobId,
        event_id: EventId,
        command: Command,
    ) -> Result<TickOutcome, RuntimeError> {
        let result = match self.admit_worker_command_with_id(report_job, event_id, command) {
            Err((RuntimeError::Store(err), PersistErrorOrigin::AcceptedJobSucceeded))
                if err.is_permanent_record_error() =>
            {
                self.admit_worker_command_with_id(
                    report_job,
                    event_id,
                    Command::ReportFailure {
                        job: report_job,
                        reason: FailureKind::ValidationRejected,
                    },
                )
                .map_err(|(fallback_err, _)| fallback_err)
            }
            Err((err, _)) => Err(err),
            Ok(outcome) => Ok(outcome),
        };
        if matches!(result, Err(RuntimeError::Store(StoreError::DuplicateEvent(dup))) if dup == event_id)
            && let Some(pending) = self.pending_report.as_mut()
        {
            pending.event_id = None;
        }
        result
    }

    fn acknowledge_pending_report(&mut self, completed: &PendingWorkerReport<Item>) {
        match self.worker.unacknowledged_report().map(normalize_worker_report) {
            None => self.worker.acknowledge_report(completed.report.job_id()),
            Some(ref unacked) if unacked == &completed.report => {
                self.worker.acknowledge_report(completed.report.job_id());
            }
            Some(_) => {}
        }
        if let Some((job, next_expected)) = next_cursor_for(&completed.report, completed.seq) {
            self.worker.restore_job_report_cursor(job, next_expected);
        }
    }

    fn admit_worker_command_with_id(
        &mut self,
        _report_job: JobId,
        event_id: EventId,
        command: Command,
    ) -> Result<TickOutcome, (RuntimeError, PersistErrorOrigin)> {
        let metadata =
            self.pending_report.as_ref().map(|p| build_accepted_report_metadata(&p.report, p.seq));
        let proposal =
            Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
        self.persisted
            .apply_and_persist_with_origin(proposal, &self.contexts, metadata.as_ref())
            .and_then(|outcome| match outcome {
                PersistedOutcome::Accepted(accepted) => {
                    if let Some(completed) = self.pending_report.take() {
                        if completed.worker_mutated
                            && let Fact::CancelAcknowledged { job, .. }
                            | Fact::JobRunning { job, .. } = accepted.payload()
                        {
                            let _ = self.recovered_jobs.insert(*job);
                        }
                        if let Some(meta) = metadata {
                            drop(self.persisted_report_metadata.insert(accepted.id(), meta));
                        }
                        self.acknowledge_pending_report(&completed);
                    }
                    Ok(TickOutcome::Progressed(accepted))
                }
                PersistedOutcome::Refused { refusal: Refusal::CapacityExceeded, .. } => {
                    Err((RuntimeError::EventLogCapacityExceeded, PersistErrorOrigin::Other))
                }
                PersistedOutcome::Refused { id, refusal } => {
                    if let Some(completed) = self.pending_report.take() {
                        self.acknowledge_pending_report(&completed);
                    }
                    Ok(TickOutcome::ReportRefused { id, reason: refusal.to_string() })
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
        self.persisted.apply_and_persist_with_origin(proposal, &self.contexts, None).and_then(
            |outcome| match outcome {
                PersistedOutcome::Accepted(accepted) => Ok(accepted),
                PersistedOutcome::Refused { refusal: Refusal::CapacityExceeded, .. } => {
                    Err((RuntimeError::EventLogCapacityExceeded, PersistErrorOrigin::Other))
                }
                PersistedOutcome::Refused { id, refusal } => {
                    Err((RuntimeError::Refused { id, refusal }, PersistErrorOrigin::Other))
                }
            },
        )
    }

    fn composite_rejection_reason_for_store_error(
        err: &StoreError,
    ) -> Option<CompositeEntryRejectionReason> {
        match err {
            StoreError::RecordTooLarge { .. } => {
                Some(CompositeEntryRejectionReason::RecordTooLarge)
            }
            StoreError::InvalidRecord(_) => Some(CompositeEntryRejectionReason::InvalidRecord),
            StoreError::DuplicateEvent(_) | StoreError::Backend(_) => None,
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
                            RuntimeError::Store(ref err),
                            PersistErrorOrigin::AcceptedCompositeEntered,
                        )) if Self::composite_rejection_reason_for_store_error(err).is_some() => {
                            let reason = Self::composite_rejection_reason_for_store_error(err)
                                .unwrap_or(CompositeEntryRejectionReason::RecordTooLarge);
                            self.apply_coordinator_command_with_id(
                                event_id,
                                Command::RejectCompositeEntry {
                                    parent_scope: ready.scope,
                                    transition: ready.transition,
                                    selected_indices: ready.selected_indices,
                                    reason,
                                },
                            )
                            .map(TickOutcome::Progressed)
                            .map_err(|(fallback_err, _)| fallback_err)
                        }
                        Err((err, _)) => Err(err),
                    }
                }
                Err(RuntimeError::Store(ref err))
                    if Self::composite_rejection_reason_for_store_error(err).is_some() =>
                {
                    let reason = Self::composite_rejection_reason_for_store_error(err)
                        .unwrap_or(CompositeEntryRejectionReason::RecordTooLarge);
                    self.apply_coordinator_command(Command::RejectCompositeEntry {
                        parent_scope: ready.scope,
                        transition: ready.transition,
                        selected_indices: ready.selected_indices,
                        reason,
                    })
                    .map(TickOutcome::Progressed)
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

    fn waiting_tick_outcome(view: ExecutionView<'_>) -> TickOutcome {
        if view.is_root_exited() && view.is_all_scopes_drained() {
            TickOutcome::Completed(view.root_exit_tokens())
        } else {
            TickOutcome::Idle
        }
    }

    fn diagnose_without_mutation(&self) -> TickOutcome {
        let view = self.persisted.view();
        match plan_submissions(&view, &self.policy) {
            SessionDisposition::Blocked(counts) => TickOutcome::Blocked(counts),
            SessionDisposition::Selected(_) => {
                let admitted = AdmissionCount::try_new(view.admission_count())
                    .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
                let queued = CreatedJobCount::try_new(view.created_jobs().len())
                    .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
                BlockedCounts::try_new(admitted, queued)
                    .map_or(TickOutcome::Idle, TickOutcome::Blocked)
            }
            SessionDisposition::Stuck(tokens) => TickOutcome::Stuck(tokens.into_vec()),
            SessionDisposition::Waiting => Self::waiting_tick_outcome(view),
        }
    }

    fn schedule_or_diagnose(&mut self) -> Result<TickOutcome, RuntimeError> {
        match plan_submissions(&self.persisted.view(), &self.policy) {
            SessionDisposition::Selected(batch) => batch
                .into_iter()
                .next()
                .map_or(Ok(TickOutcome::Idle), |job_id| self.submit_and_dispatch(job_id)),
            SessionDisposition::Blocked(counts) => Ok(TickOutcome::Blocked(counts)),
            SessionDisposition::Stuck(tokens) => Ok(TickOutcome::Stuck(tokens.into_vec())),
            SessionDisposition::Waiting => Ok(Self::waiting_tick_outcome(self.persisted.view())),
        }
    }

    fn submit_and_dispatch(&mut self, job_id: JobId) -> Result<TickOutcome, RuntimeError> {
        let (scope, transition) = self
            .persisted
            .view()
            .job(job_id)
            .map(|rec| (rec.scope, rec.transition))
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
        let accepted =
            self.apply_coordinator_command(Command::SubmitJob { job: job_id, deadline_epoch_ms })?;
        match self.worker.dispatch(DispatchedJob {
            job_id,
            scope,
            transition,
            input,
            deadline_epoch_ms,
        }) {
            Ok(()) => Ok(TickOutcome::Progressed(accepted)),
            Err(worker_err) => {
                self.pending_dispatch_failure = Some(job_id);
                Err(RuntimeError::Worker(worker_err))
            }
        }
    }
}

fn recovered_reconcile_command(view: ExecutionView<'_>, job: JobId) -> Option<Command> {
    let rec = view.job(job)?;
    match rec.phase {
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
            && view.job(*job).is_some_and(|rec| rec.phase == JobPhase::CancelObserved)
        {
            let _ = observed.insert(*job);
        }
    }
    observed
}

fn collect_outstanding_cancel_jobs(view: ExecutionView<'_>) -> BTreeMap<JobId, EventId> {
    let mut pending_cancels = BTreeMap::new();
    for accepted in view.event_log().accepted() {
        if let Fact::CancelRequested { job, .. } = accepted.payload()
            && view.job(*job).is_some_and(|rec| {
                matches!(
                    rec.phase,
                    JobPhase::Submitted
                        | JobPhase::Running
                        | JobPhase::InDoubt
                        | JobPhase::CancelObserved
                        | JobPhase::Cancelled
                        | JobPhase::Failed
                )
            })
        {
            let _ = pending_cancels.insert(*job, accepted.id());
        }
    }
    pending_cancels
}

fn collect_superseded_retried_jobs(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut retried = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        if let Fact::JobRetried { superseded, .. } = accepted.payload() {
            let _ = retried.insert(*superseded);
        }
    }
    retried
}

fn redeliver_outstanding_cancels<Item, W: WorkerPort<Item>>(
    view: ExecutionView<'_>,
    worker: &mut W,
) {
    for (job, cancel_event) in collect_outstanding_cancel_jobs(view) {
        worker.send_cancel_with_token(job, cancel_event);
    }
    for job in collect_superseded_retried_jobs(view) {
        worker.send_cancel(job);
    }
}

const fn fact_worker_report_job(fact: &Fact) -> Option<JobId> {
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
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. } => None,
    }
}

fn restore_worker_report_cursors<Item, S: EventLogStore, W: WorkerPort<Item>>(
    persisted: &PersistedState<S>,
    worker: &mut W,
) {
    let view = persisted.view();
    let mut counts: BTreeMap<JobId, u64> = BTreeMap::new();
    for accepted in view.event_log().accepted() {
        if let Fact::JobSubmitted { job, .. } = accepted.payload() {
            let _ = counts.entry(*job).or_insert(0);
        }
        if accepted.id().producer() == WORKER_PRODUCER.as_inner()
            && let Some(job) = fact_worker_report_job(accepted.payload())
            && let Some(count) = counts.get_mut(&job)
        {
            *count = count.saturating_add(1);
        }
    }
    let mut cursors: BTreeMap<JobId, JobReportSeq> = counts
        .into_iter()
        .map(|(job, persisted_reports)| {
            let next_expected = JobReportSeq::try_new(persisted_reports.saturating_add(1))
                .unwrap_or(JobReportSeq::MAX);
            (job, next_expected)
        })
        .collect();
    for (job, next_expected) in persisted.store().job_report_cursors() {
        let _ = cursors
            .entry(job)
            .and_modify(|cur| *cur = (*cur).max(next_expected))
            .or_insert(next_expected);
    }
    for (job, next_expected) in cursors {
        worker.restore_job_report_cursor(job, next_expected);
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

fn has_retry_evidence_in_current_in_doubt(
    accepted: &[Accepted<Fact>],
    target_job: JobId,
    target_evidence: RetrySafetyEvidence,
) -> bool {
    let Some(in_doubt_idx) = accepted
        .iter()
        .rposition(|ev| matches!(ev.payload(), Fact::JobInDoubt { job, .. } if *job == target_job))
    else {
        return false;
    };
    accepted[in_doubt_idx + 1..].iter().any(|ev| {
        matches!(
            ev.payload(),
            Fact::RetryEvidenceRecorded { job, evidence, .. }
                if *job == target_job && *evidence == target_evidence
        )
    })
}

fn next_cursor_for<Item>(
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
) -> Option<(JobId, JobReportSeq)> {
    seq.map(|s| (report.job_id(), s.next().unwrap_or(JobReportSeq::MAX)))
}

fn persist_consumed_cursor<Item, S: EventLogStore>(
    persisted: &mut PersistedState<S>,
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
) -> Result<(), RuntimeError> {
    if let Some((job, next_expected)) = next_cursor_for(report, seq) {
        persisted.persist_job_report_cursor(job, next_expected)?;
    }
    Ok(())
}

fn build_accepted_report_metadata<Item: Hash>(
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
) -> AcceptedReportMetadata {
    let report_digest = Some(compute_worker_report_digest(report));
    let (expansion_identity, succeeded_outcome) = match report {
        WorkerReport::Succeeded { outcome, expansion, .. } => {
            (Some(ExpansionProposalIdentity::from_proposal(expansion.as_ref())), Some(*outcome))
        }
        _ => (None, None),
    };
    AcceptedReportMetadata {
        report_digest,
        expansion_identity,
        succeeded_outcome,
        job_report_cursor: next_cursor_for(report, seq),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal recovery helper matching persisted JobSucceeded/ValidationRejected facts"
)]
fn is_succeeded_report_already_persisted<
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    report_digest: WorkerReportDigest,
    job: JobId,
    outcome: GuardTag,
    context_delta: &[Item],
    expansion: Option<&ExpansionProposal>,
) -> bool {
    let accepted = persisted.view().event_log().accepted();
    let expected_identity = ExpansionProposalIdentity::from_proposal(expansion);
    let recorded_metadata = |ev_id: EventId| {
        persisted
            .store()
            .accepted_report_metadata(ev_id)
            .or_else(|| in_memory_metadata.get(&ev_id).cloned())
    };
    accepted.iter().enumerate().any(|(idx, ev)| match ev.payload() {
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
            if let Some(meta) = recorded_metadata(ev.id())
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
                (Some(proposal), Some(persisted_wf)) => {
                    proposal.resolve(catalog).as_ref() == Some(persisted_wf)
                }
                _ => false,
            };
            if !expansion_matches {
                return false;
            }
            let Ok(input) = persisted.derive_effective_input(job, contexts) else {
                return false;
            };
            let Ok(expected_ctx) = input.context().extend_checked_bytes(context_delta) else {
                return false;
            };
            contexts.get(*output_context_id) == Some(&expected_ctx)
        }
        Fact::JobFailed { job: persisted_job, reason: FailureKind::ValidationRejected, .. } => {
            if *persisted_job != job
                || phase_before_fact_for_job(accepted, job, idx) != Some(JobPhase::Running)
            {
                return false;
            }
            if let Some(meta) = recorded_metadata(ev.id()) {
                return meta.expansion_identity.as_ref() == Some(&expected_identity)
                    && meta.succeeded_outcome == Some(outcome)
                    && meta.report_digest == Some(report_digest);
            }
            let missing_pattern = expansion.is_some_and(|p| p.resolve(catalog).is_none());
            let context_overflow = match persisted.derive_effective_input(job, contexts) {
                Ok(input) => input.context().extend_checked_bytes(context_delta).is_err(),
                Err(KernelError::Context(
                    ContextError::LimitExceeded | ContextError::ByteLimitExceeded,
                )) => true,
                Err(_) => false,
            };
            missing_pattern || context_overflow
        }
        _ => false,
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
    requires_cancel_token: bool,
    report: &WorkerReport<Item>,
) -> bool {
    let view = persisted.view();
    let accepted = view.event_log().accepted();
    let report_digest = compute_worker_report_digest(report);
    let recorded_metadata = |ev_id: EventId| {
        persisted
            .store()
            .accepted_report_metadata(ev_id)
            .or_else(|| in_memory_metadata.get(&ev_id).cloned())
    };
    match report {
        WorkerReport::CancelAcknowledged { job } => !requires_cancel_token
            && accepted.iter().any(
                |ev| matches!(ev.payload(), Fact::CancelAcknowledged { job: j, .. } if j == job),
            ),
        WorkerReport::CancelAcknowledgedWithToken { job, cancel_event } => view
            .cancel_requested_event(*job)
            == Some(*cancel_event)
            && accepted.iter().any(
                |ev| matches!(ev.payload(), Fact::CancelAcknowledged { job: j, .. } if j == job),
            ),
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            is_succeeded_report_already_persisted(
                persisted,
                catalog,
                contexts,
                in_memory_metadata,
                report_digest,
                *job,
                *outcome,
                context_delta,
                expansion.as_ref(),
            )
        }
        WorkerReport::Failed { job, reason: FailureKind::Cancelled } => accepted
            .iter()
            .any(|ev| matches!(ev.payload(), Fact::JobCancelled { job: j, .. } if j == job)),
        WorkerReport::Failed { job, reason } => accepted.iter().any(|ev| {
            matches!(
                ev.payload(),
                Fact::JobFailed { job: j, reason: r, .. } if j == job && r == reason
            ) && recorded_metadata(ev.id()).is_none_or(|meta| {
                meta.expansion_identity.is_none()
                    && meta.report_digest.is_none_or(|d| d == report_digest)
            })
        }),
        WorkerReport::Started { job } => {
            view.job(*job).is_some_and(|rec| rec.phase == JobPhase::Running)
                && last_phase_transition_for_job(accepted, *job)
                    == Some((JobPhase::Submitted, JobPhase::Running))
        }
        WorkerReport::Reconciled { job } => {
            view.job(*job).is_some_and(|rec| rec.phase == JobPhase::Running)
                && last_phase_transition_for_job(accepted, *job)
                    == Some((JobPhase::InDoubt, JobPhase::Running))
        }
        WorkerReport::RetryEvidence { job, evidence } => {
            view.job(*job).is_some_and(|rec| rec.phase == JobPhase::InDoubt)
                && has_retry_evidence_in_current_in_doubt(accepted, *job, *evidence)
        }
        WorkerReport::InDoubt { .. } | WorkerReport::LateNotification { .. } => false,
    }
}

fn is_capped_late_notification<Item>(view: ExecutionView<'_>, report: &WorkerReport<Item>) -> bool {
    let WorkerReport::LateNotification { job, .. } = report else {
        return false;
    };
    let Some(record) = view.job(*job) else {
        return false;
    };
    let Some(count) = view.late_notification_count(*job) else {
        return false;
    };
    matches!(record.phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
        && (!count.can_record() || !view.session_late_notification_count().can_record())
}

fn is_capped_retry_evidence<Item>(view: ExecutionView<'_>, report: &WorkerReport<Item>) -> bool {
    let WorkerReport::RetryEvidence { job, .. } = report else {
        return false;
    };
    let Some(record) = view.job(*job) else {
        return false;
    };
    if record.phase != JobPhase::InDoubt {
        return false;
    }
    if record.cancel_requested {
        return true;
    }
    view.retry_evidence_count(*job).is_some_and(|count| !count.can_record())
}

fn is_capped_droppable_report<Item>(view: ExecutionView<'_>, report: &WorkerReport<Item>) -> bool {
    is_capped_late_notification(view, report) || is_capped_retry_evidence(view, report)
}

enum UnackedReconcileOutcome<Item> {
    None,
    AcknowledgedPersisted,
    DroppedCapped,
    RetainedUnresolved { report: WorkerReport<Item>, seq: Option<JobReportSeq> },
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
    worker: &mut W,
) -> Result<UnackedReconcileOutcome<Item>, RuntimeError> {
    let Some(report) = worker.unacknowledged_report() else {
        return Ok(UnackedReconcileOutcome::None);
    };
    let seq = worker.unacknowledged_report_seq();
    let outcome = if is_unacknowledged_report_already_persisted(
        persisted,
        catalog,
        contexts,
        in_memory_metadata,
        worker.requires_cancel_token(),
        &report,
    ) {
        UnackedReconcileOutcome::AcknowledgedPersisted
    } else if is_capped_droppable_report(persisted.view(), &report) {
        UnackedReconcileOutcome::DroppedCapped
    } else {
        return Ok(UnackedReconcileOutcome::RetainedUnresolved {
            report: normalize_worker_report(report),
            seq,
        });
    };
    persist_consumed_cursor(persisted, &report, seq)?;
    worker.acknowledge_report(report.job_id());
    Ok(outcome)
}

fn compute_worker_report_digest<Item: Hash>(report: &WorkerReport<Item>) -> WorkerReportDigest {
    let mut hasher = Fnv1a128Hasher::new();
    hasher.feed_bytes(b"symbiote:worker-report:v1");
    match report {
        WorkerReport::Started { job } => {
            hasher.feed_u8(0);
            hasher.feed_u64(job.as_u64());
        }
        WorkerReport::InDoubt { job } => {
            hasher.feed_u8(1);
            hasher.feed_u64(job.as_u64());
        }
        WorkerReport::Reconciled { job } => {
            hasher.feed_u8(2);
            hasher.feed_u64(job.as_u64());
        }
        WorkerReport::RetryEvidence { job, evidence } => {
            hasher.feed_u8(3);
            hasher.feed_u64(job.as_u64());
            evidence.hash(&mut hasher);
        }
        WorkerReport::CancelAcknowledged { job } => {
            hasher.feed_u8(4);
            hasher.feed_u64(job.as_u64());
        }
        WorkerReport::CancelAcknowledgedWithToken { job, cancel_event } => {
            hasher.feed_u8(5);
            hasher.feed_u64(job.as_u64());
            hasher.feed_u16(*cancel_event.producer());
            hasher.feed_u64(*cancel_event.seq());
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            hasher.feed_u8(6);
            hasher.feed_u64(job.as_u64());
            hasher.feed_u16(*outcome.as_inner());
            hasher.feed_len(context_delta.len());
            for (idx, item) in context_delta.iter().enumerate() {
                hasher.feed_len(idx);
                item.hash(&mut hasher);
                hasher.feed_u8(0xff);
            }
            match expansion {
                None => hasher.feed_u8(0),
                Some(ExpansionProposal::Inline(workflow)) => {
                    hasher.feed_u8(1);
                    hash_workflow_net(&mut hasher, workflow);
                }
                Some(ExpansionProposal::PatternRef { id, version }) => {
                    hasher.feed_u8(2);
                    let raw = id.as_str().as_bytes();
                    hasher.feed_len(raw.len());
                    hasher.feed_bytes(raw);
                    match version {
                        None => hasher.feed_u8(0),
                        Some(ver) => {
                            hasher.feed_u8(1);
                            hasher.feed_u16(*ver.as_inner());
                        }
                    }
                }
            }
        }
        WorkerReport::Failed { job, reason } => {
            hasher.feed_u8(7);
            hasher.feed_u64(job.as_u64());
            reason.hash(&mut hasher);
        }
        WorkerReport::LateNotification { job, detail } => {
            hasher.feed_u8(8);
            hasher.feed_u64(job.as_u64());
            hasher.feed_len(detail.len());
            hasher.feed_bytes(detail.as_bytes());
        }
    }
    WorkerReportDigest::from_u128(hasher.state)
}

struct Fnv1a128Hasher {
    state: u128,
}

impl Fnv1a128Hasher {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    const fn new() -> Self {
        Self { state: Self::OFFSET_BASIS }
    }

    fn feed_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u128::from(byte);
            self.state = self.state.wrapping_mul(Self::PRIME);
        }
    }

    fn feed_u8(&mut self, value: u8) {
        self.feed_bytes(&[value]);
    }

    fn feed_u16(&mut self, value: u16) {
        self.feed_bytes(&value.to_le_bytes());
    }

    fn feed_u64(&mut self, value: u64) {
        self.feed_bytes(&value.to_le_bytes());
    }

    fn feed_len(&mut self, len: usize) {
        self.feed_u64(u64::try_from(len).unwrap_or(u64::MAX));
    }

    const fn finish_digest(&self) -> SessionOriginDigest {
        SessionOriginDigest::from_u128(self.state)
    }
}

impl Hasher for Fnv1a128Hasher {
    fn finish(&self) -> u64 {
        self.finish_digest().low()
    }

    fn write(&mut self, bytes: &[u8]) {
        self.feed_bytes(bytes);
    }

    fn write_usize(&mut self, i: usize) {
        self.feed_len(i);
    }
}

fn hash_workflow_net(hasher: &mut Fnv1a128Hasher, workflow: &WorkflowNet<CapabilityId, GuardTag>) {
    hasher.feed_u16(*workflow.entry().as_inner());
    hasher.feed_u16(*workflow.exit().as_inner());
    hasher.feed_len(workflow.terminals().len());
    for place in workflow.terminals() {
        hasher.feed_u16(*place.as_inner());
    }
    hasher.feed_len(workflow.net().places().len());
    for place in workflow.net().places() {
        hasher.feed_u16(*place.as_inner());
    }
    hasher.feed_len(workflow.net().transitions().len());
    for transition in workflow.net().transitions() {
        hasher.feed_u16(*transition.id().as_inner());
        hasher.feed_len(transition.inputs().len());
        for port in transition.inputs() {
            hasher.feed_u16(*port.place().as_inner());
            let kind_tag = match port.kind() {
                PortKind::Dependency => 0u8,
                PortKind::Control => 1u8,
            };
            hasher.feed_u8(kind_tag);
            match port.guard() {
                None => hasher.feed_u8(0),
                Some(tag) => {
                    hasher.feed_u8(1);
                    hasher.feed_u16(*tag.as_inner());
                }
            }
        }
        hasher.feed_len(transition.outputs().len());
        for place in transition.outputs() {
            hasher.feed_u16(*place.as_inner());
        }
        match transition.body() {
            TransitionBody::Atomic(cap) => {
                hasher.feed_u8(0);
                hasher.feed_u16(cap.as_u16());
            }
            TransitionBody::Composite(child) => {
                hasher.feed_u8(1);
                hash_workflow_net(hasher, child);
            }
        }
    }
}

fn derive_session_binding<Item: Hash>(
    view: ExecutionView<'_>,
    contexts: &ContextStore<Item>,
) -> Option<SessionBinding> {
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
            let mut hasher = Fnv1a128Hasher::new();
            hasher.feed_bytes(b"symbiote:session-binding:v1");
            hasher.feed_u16(*accepted.id().producer());
            hasher.feed_u64(*accepted.id().seq());
            hasher.feed_u64(session.as_u64());
            hasher.feed_u16(*entry_outcome.as_inner());
            hasher.feed_u64(*initial_context_id.as_inner());
            hasher.feed_len(initial_context.items().len());
            for (idx, item) in initial_context.items().iter().enumerate() {
                hasher.feed_len(idx);
                item.hash(&mut hasher);
                hasher.feed_u8(0xff);
            }
            hash_workflow_net(&mut hasher, workflow);
            let base_digest = hasher.finish_digest();
            let digest = match run_salt {
                Some(salt) => base_digest.with_run_salt(*salt),
                None => base_digest,
            };
            return Some(SessionBinding::new(*session, digest));
        }
    }
    None
}

fn check_worker_binding_compatible<Item, W: WorkerPort<Item>>(
    worker: &W,
    expected: Option<SessionBinding>,
) -> Result<(), RuntimeError> {
    match expected {
        None => match worker.session_binding() {
            Some(actual) => Err(RuntimeError::WorkerSessionMismatch { expected: None, actual }),
            None => {
                if worker.retention_state().has_retained_work() {
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                } else {
                    Ok(())
                }
            }
        },
        Some(expected_binding) => {
            worker.verify_session_binding(expected_binding).map_err(|err| match err {
                WorkerSessionError::AlreadyBound(actual) => {
                    RuntimeError::WorkerSessionMismatch { expected: Some(expected_binding), actual }
                }
                WorkerSessionError::DirtyUnbound => {
                    RuntimeError::DirtyUnboundWorker { expected: Some(expected_binding) }
                }
            })
        }
    }
}

fn verify_or_bind_worker<Item, W: WorkerPort<Item>>(
    worker: &mut W,
    expected: Option<SessionBinding>,
) -> Result<(), RuntimeError> {
    check_worker_binding_compatible(worker, expected)?;
    if let Some(expected_binding) = expected {
        if let Err(err) = worker.bind_session(expected_binding) {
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
        Fact::JobSubmitted { .. }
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
        | Fact::SpliceRejected { .. } => {}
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
    requires_cancel_token: bool,
    report: &WorkerReport<Item>,
) -> Result<Command, RuntimeError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    P: PatternCatalog<CapabilityId, GuardTag>,
    C: ContextStoreSink<Item>,
{
    match report {
        WorkerReport::Started { job } => Ok(Command::MarkRunning { job: *job }),
        WorkerReport::InDoubt { job } => Ok(Command::MarkInDoubt { job: *job }),
        WorkerReport::Reconciled { job } => Ok(Command::ReconcileRunning { job: *job }),
        WorkerReport::RetryEvidence { job, evidence } => {
            Ok(Command::RecordRetryEvidence { job: *job, evidence: *evidence })
        }
        WorkerReport::CancelAcknowledged { job } => {
            if requires_cancel_token
                && persisted
                    .view()
                    .job(*job)
                    .is_some_and(|rec| rec.phase == JobPhase::Running && rec.cancel_requested)
            {
                // Uncorrelated CancelAcknowledged from a token-enforcing worker must be refused
                // cleanly via the kernel without transitioning Running -> CancelObserved.
                Ok(Command::MarkRunning { job: *job })
            } else {
                Ok(Command::AcknowledgeCancel { job: *job, cancel_event: None })
            }
        }
        WorkerReport::CancelAcknowledgedWithToken { job, cancel_event } => {
            Ok(Command::AcknowledgeCancel { job: *job, cancel_event: Some(*cancel_event) })
        }
        WorkerReport::Failed { job, reason } => {
            if persisted.view().job(*job).is_some_and(|rec| rec.phase == JobPhase::Created) {
                // Workers only observe admitted Jobs; route premature Created failures
                // to a kernel-refused transition so EventId rejection persists cleanly
                // without killing undispatched work.
                Ok(Command::MarkRunning { job: *job })
            } else {
                Ok(Command::ReportFailure { job: *job, reason: *reason })
            }
        }
        WorkerReport::LateNotification { job, detail } => {
            Ok(Command::RecordLateNotification { job: *job, detail: detail.clone() })
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            if persisted.view().job(*job).is_none_or(|rec| rec.phase != JobPhase::Running) {
                return Ok(Command::ReportSuccess {
                    job: *job,
                    outcome: *outcome,
                    output_context_id: ContextId::const_new::<1>(),
                    proposed_expansion: None,
                });
            }

            let resolved_expansion = match expansion.as_ref() {
                None => Some(None),
                Some(proposal) => proposal.resolve(catalog).map(Some),
            };
            let Some(proposed_expansion) = resolved_expansion else {
                return Ok(Command::ReportFailure {
                    job: *job,
                    reason: FailureKind::ValidationRejected,
                });
            };

            let input = match persisted.derive_effective_input(*job, contexts) {
                Ok(input) => input,
                Err(KernelError::Context(
                    ContextError::LimitExceeded | ContextError::ByteLimitExceeded,
                )) => {
                    return Ok(Command::ReportFailure {
                        job: *job,
                        reason: FailureKind::ValidationRejected,
                    });
                }
                Err(err) => return Err(RuntimeError::Kernel(err)),
            };
            let Ok(extended) = input.context().extend_checked_bytes(context_delta) else {
                return Ok(Command::ReportFailure {
                    job: *job,
                    reason: FailureKind::ValidationRejected,
                });
            };
            let output_context_id = match contexts
                .intern_with_persist(extended, |id, ctx| context_sink.persist_context(id, ctx))
            {
                Ok(inner) => inner.map_err(RuntimeError::Context)?,
                Err(err) if err.is_permanent_record_error() => {
                    return Ok(Command::ReportFailure {
                        job: *job,
                        reason: FailureKind::ValidationRejected,
                    });
                }
                Err(err) => return Err(RuntimeError::Store(err)),
            };
            if let Some(stored) = contexts.get(output_context_id) {
                context_sink
                    .ensure_persisted(output_context_id, stored)
                    .map_err(RuntimeError::Store)?;
            }

            Ok(Command::ReportSuccess {
                job: *job,
                outcome: *outcome,
                output_context_id,
                proposed_expansion,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    use symbiote_atlas::{
        InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, composite_step,
        sequence,
    };
    use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
    use symbiote_event_log::{EventId, Refusal};
    use symbiote_kernel::{
        CapabilityId, CompositeEntryRejectionReason, Fact, FailureKind, JobId, JobPhase,
        KernelError, KernelToken, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId,
        ScopeInstanceId, SessionId, UnmatchedDataToken,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };
    use symbiote_scheduler::{
        AdmissionCount, BlockedCounts, Capacity, CausalFifoRanker, CreatedJobCount, SchedulerPolicy,
    };

    use super::{COORDINATOR_PRODUCER, Coordinator, RuntimeError, TickOutcome, WORKER_PRODUCER};
    use crate::domain::{
        SessionBinding, SessionOriginDigest, TickKind, TickMode, WorkerJobOwnership,
        WorkerSessionError, WorkerSessionSlot,
    };
    use crate::env::{DeterministicEnv, EnvError};
    use crate::event_store::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
    use crate::worker::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};

    #[derive(Debug, Default)]
    struct MockWorker {
        dispatched: Vec<DispatchedJob<String>>,
        cancelled: Vec<JobId>,
        reports: VecDeque<WorkerReport<String>>,
        reject_dispatch: Option<String>,
    }

    impl WorkerPort<String> for MockWorker {
        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            if let Some(reason) = &self.reject_dispatch {
                return Err(WorkerError::DispatchRejected(reason.clone()));
            }
            self.dispatched.push(job);
            Ok(())
        }

        fn send_cancel(&mut self, job: JobId) {
            self.cancelled.push(job);
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.reports.pop_front()
        }
    }

    type TestCoord = Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        MockWorker,
        DeterministicEnv,
        CausalFifoRanker,
    >;

    fn make_coordinator(capacity: usize) -> TestCoord {
        Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(
                Capacity::try_new(capacity).unwrap_or(Capacity::const_new::<4>()),
                CausalFifoRanker,
            ),
            ContextStore::new(),
        )
    }

    fn control_only_composite_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        sequence(vec![CapabilityId::const_new::<2>()])
            .ok()
            .and_then(|child| {
                Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::control(p1, None)],
                    vec![p2],
                    child,
                )
                .ok()
            })
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
    }

    mod runtime_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let checked = EventId::try_new(1, 1).ok().map(|eid| {
                let cases = [
                    RuntimeError::Store(StoreError::Backend("io".to_owned())),
                    RuntimeError::Worker(WorkerError::DispatchRejected("busy".to_owned())),
                    RuntimeError::Env(EnvError::JobIdExhausted),
                    RuntimeError::Kernel(KernelError::SessionNotStarted),
                    RuntimeError::Refused {
                        id: eid,
                        refusal: Refusal::DomainRejected(KernelError::SessionNotStarted),
                    },
                    RuntimeError::Context(ContextError::LimitExceeded),
                    RuntimeError::SnapshotConflict(eid),
                    RuntimeError::IncompleteContextRecovery(
                        symbiote_context::ContextId::const_new::<1>(),
                    ),
                    RuntimeError::EventLogCapacityExceeded,
                    RuntimeError::PendingDispatchFailure(JobId::const_new::<1>()),
                    RuntimeError::PendingWorkerReport(JobId::const_new::<2>()),
                    RuntimeError::WorkerStillOwnsJob(JobId::const_new::<3>()),
                    RuntimeError::WorkerSessionMismatch {
                        expected: Some(SessionBinding::new(
                            SessionId::const_new::<1>(),
                            SessionOriginDigest::from_bytes(b"expected"),
                        )),
                        actual: SessionBinding::new(
                            SessionId::const_new::<2>(),
                            SessionOriginDigest::from_bytes(b"actual"),
                        ),
                    },
                    RuntimeError::WorkerSessionMismatch {
                        expected: None,
                        actual: SessionBinding::new(
                            SessionId::const_new::<2>(),
                            SessionOriginDigest::from_bytes(b"actual"),
                        ),
                    },
                    RuntimeError::DirtyUnboundWorker {
                        expected: Some(SessionBinding::new(
                            SessionId::const_new::<1>(),
                            SessionOriginDigest::from_bytes(b"expected"),
                        )),
                    },
                    RuntimeError::DirtyUnboundWorker { expected: None },
                    RuntimeError::StoreNotEmpty,
                ];
                for err in cases {
                    assert_eq!(err.clone(), err);
                    assert_ne!(format!("{err:?}"), "");
                    assert_ne!(err.to_string(), "");
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod tick_outcome {
        use super::*;

        #[test]
        fn kind_maps_all_six_variants() {
            let mut coord = make_coordinator(2);
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.zip(EventId::try_new(2, 1).ok()).map(|(wf, eid)| {
                let started = coord.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                );
                assert_eq!(
                    started.map(|acc| {
                        let out = TickOutcome::Progressed(acc);
                        assert_eq!(out.clone(), out);
                        out.kind()
                    }),
                    Ok(TickKind::Progressed)
                );
                let refused = TickOutcome::ReportRefused { id: eid, reason: "bad".to_owned() };
                assert_eq!(refused.clone(), refused);
                assert_eq!(refused.kind(), TickKind::ReportRefused);
                let completed = TickOutcome::Completed(Vec::new());
                assert_eq!(completed.clone(), completed);
                assert_eq!(completed.kind(), TickKind::Completed);
                let blocked_counts = BlockedCounts::try_new(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<0>(),
                );
                assert!(blocked_counts.is_ok());
                if let Ok(counts) = blocked_counts {
                    let blocked = TickOutcome::Blocked(counts);
                    assert_eq!(blocked.clone(), blocked);
                    assert_eq!(blocked.kind(), TickKind::Blocked);
                }
                let stuck = TickOutcome::Stuck(vec![UnmatchedDataToken {
                    scope: ROOT_SCOPE_ID,
                    place: PlaceId::const_new::<1>(),
                    token_index: 0,
                    token: KernelToken::new(
                        eid,
                        symbiote_context::ContextId::const_new::<1>(),
                        GuardTag::const_new::<1>(),
                    ),
                }]);
                assert_eq!(stuck.clone(), stuck);
                assert_eq!(stuck.kind(), TickKind::Stuck);
                assert_eq!(TickOutcome::Idle.clone(), TickOutcome::Idle);
                assert_eq!(TickOutcome::Idle.kind(), TickKind::Idle);
            });
            assert_eq!(checked, Some(()));
        }
    }

    pub(in crate::coordinator) mod coordinator {
        use super::*;

        #[test]
        fn executes_atomic_sequence_and_exposes_accessors() {
            assert_eq!(COORDINATOR_PRODUCER.as_u16(), 1);
            assert_eq!(WORKER_PRODUCER.as_u16(), 2);

            let mut coord = make_coordinator(2);
            assert_ne!(format!("{coord:?}"), "");
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            assert_eq!(coord.policy().capacity(), Capacity::const_new::<2>());
            assert!(coord.store().is_empty());
            assert_eq!(coord.worker().dispatched.len(), 0);
            assert!(coord.contexts().is_empty());

            let checked =
                sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                    .ok()
                    .zip(Context::try_new(vec!["init".to_owned()]).ok())
                    .map(|(wf, init_ctx)| {
                        let tag = GuardTag::const_new::<1>();
                        assert!(
                            coord
                                .start_session(
                                    SessionId::const_new::<1>(),
                                    wf.clone(),
                                    init_ctx,
                                    tag
                                )
                                .is_ok()
                        );
                        // Duplicate start_session is refused and rejected ID is persisted.
                        assert_eq!(
                            coord
                                .start_session(
                                    SessionId::const_new::<1>(),
                                    wf,
                                    Context::empty(),
                                    tag,
                                )
                                .err()
                                .map(|err| err.to_string().contains("session has already started")),
                            Some(true)
                        );
                        assert_eq!(coord.store().rejected_reasons().len(), 1);

                        // Tick 1: CreateJob(1), Tick 2: SubmitJob(1) + dispatch.
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(coord.worker().dispatched.len(), 1);
                        assert_eq!(
                            coord.tick().ok(),
                            BlockedCounts::try_new(
                                AdmissionCount::const_new::<1>(),
                                CreatedJobCount::const_new::<0>(),
                            )
                            .ok()
                            .map(TickOutcome::Blocked)
                        );

                        // Worker finishes job 1 with context_delta.
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: JobId::const_new::<1>(),
                            outcome: tag,
                            context_delta: vec!["step1".to_owned()],
                            expansion: None,
                        });
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                        // Job 2 created and dispatched with accumulated context ["init", "step1"].
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(
                            coord.worker().dispatched[1].input.context().items(),
                            &["init".to_owned(), "step1".to_owned()]
                        );

                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: JobId::const_new::<2>(),
                            outcome: tag,
                            context_delta: vec!["step2".to_owned()],
                            expansion: None,
                        });
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                        let done = coord.tick();
                        assert_eq!(done.as_ref().map(TickOutcome::kind), Ok(TickKind::Completed));
                        let final_ctx = coord
                            .view()
                            .root_exit_tokens()
                            .first()
                            .and_then(|t| coord.contexts().get(*t.data()));
                        assert_eq!(
                            final_ctx.map(Context::items),
                            Some(&["init".to_owned(), "step1".to_owned(), "step2".to_owned()][..])
                        );
                    });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn handles_composite_control_only_nested_and_post_splice_entries() {
            // Part A: control-only composite entry yields empty child context.
            let checked_ctrl = control_only_composite_workflow()
                .zip(Context::try_new(vec!["ignored".to_owned()]).ok())
                .map(|(wf, ctx)| {
                    let mut coord = make_coordinator(2);
                    let tag = GuardTag::const_new::<1>();
                    assert!(coord.start_session(SessionId::const_new::<1>(), wf, ctx, tag).is_ok());
                    // EnterComposite -> CreateJob -> SubmitJob.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert!(coord.worker().dispatched[0].input.context().is_empty());
                });
            assert_eq!(checked_ctrl, Some(()));

            // Part B: splice introducing a nested composite transition, then enter & exit both scopes.
            let inner = sequence(vec![CapabilityId::const_new::<3>()]).ok();
            let comp = inner.and_then(|c| composite_step(c).ok());
            let outer_comp = comp.and_then(|c| composite_step(c).ok());
            let root = sequence(vec![CapabilityId::const_new::<1>()]).ok();

            let checked_nested = root.zip(outer_comp).map(|(root_wf, splice_wf)| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), root_wf, Context::empty(), tag,)
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    context_delta: vec!["spliced".to_owned()],
                    expansion: Some(ExpansionProposal::Inline(splice_wf)),
                });
                // Started, Succeeded, AdmitSplice, EnterComposite(outer), EnterComposite(inner), CreateJob, SubmitJob.
                for _ in 0..7 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                assert_eq!(coord.view().scope_rollup().len(), 3);
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<2>(),
                    outcome: tag,
                    context_delta: vec!["leaf".to_owned()],
                    expansion: None,
                });
                // Started, Succeeded, ExitComposite(inner), ExitComposite(outer).
                for _ in 0..4 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            });
            assert_eq!(checked_nested, Some(()));
        }

        #[test]
        fn handles_missing_pattern_ref_context_overflow_unknown_job_and_dispatch_error() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let missing_id = PatternId::try_new("core/absent".to_owned()).ok();
            let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
                let tag = GuardTag::const_new::<1>();

                // 1. Unknown job report is refused cleanly.
                let mut c1 = make_coordinator(2);
                assert!(
                    c1.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .is_ok()
                );
                c1.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<99>(),
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // 2. Missing PatternRef fails job with ValidationRejected.
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c1.worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                c1.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: missing_id,
                        version: None,
                    }),
                });
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    c1.view().job(JobId::const_new::<1>()).map(|r| r.phase),
                    Some(JobPhase::Failed)
                );
                assert_eq!(
                    c1.view()
                        .event_log()
                        .accepted()
                        .last()
                        .map(|ev| { format!("{:?}", ev.payload()).contains("ValidationRejected") }),
                    Some(true)
                );

                // 3. Context overflow on context_delta fails job with ValidationRejected.
                let mut c2 = make_coordinator(2);
                assert!(
                    c2.start_session(
                        SessionId::const_new::<2>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .is_ok()
                );
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c2.worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                c2.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                    expansion: None,
                });
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    c2.view().job(JobId::const_new::<1>()).map(|r| r.phase),
                    Some(JobPhase::Failed)
                );

                // 4. Worker dispatch rejection propagates RuntimeError::Worker.
                let mut c3 = make_coordinator(2);
                c3.worker_mut().reject_dispatch = Some("offline".to_owned());
                assert!(
                    c3.start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    c3.tick(),
                    Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn handles_cancel_indoubt_retry_late_notification_and_stuck() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let stuck_wf = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, Some(GuardTag::const_new::<9>()))],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());

            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.zip(stuck_wf).map(|(wf, stuck_wf)| {
                let tag = GuardTag::const_new::<1>();

                // Stuck check.
                let mut stuck_coord = make_coordinator(2);
                assert!(
                    stuck_coord
                        .start_session(SessionId::const_new::<1>(), stuck_wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(stuck_coord.tick().map(|o| o.kind()), Ok(TickKind::Stuck));

                // Cancel race + InDoubt + Reconciled + Retry + LateNotification.
                let mut coord = make_coordinator(2);
                assert!(
                    coord
                        .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::explicit_policy(
                            RetryWitnessId::const_new::<5>(),
                        ),
                    });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let ev_id = coord
                    .view()
                    .event_log()
                    .accepted()
                    .last()
                    .map(symbiote_event_log::Accepted::id);
                assert_eq!(ev_id.map(|id| coord.retry_job(j1, id).is_ok()), Some(true));
                coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                    job: j1,
                    detail: "predecessor resurfaced".to_owned(),
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().late_notifications(j1).len(), 1);

                // Replacement job 2 submits, goes InDoubt, reconciles, receives cancel, refuses success, cancels.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j2 = JobId::const_new::<2>();
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(coord.request_cancel(j2).is_ok());
                // Prior worker_mut() syncs fenced superseded retried j1 before j2 cancellation.
                assert_eq!(coord.worker().cancelled, vec![j1, j1, j2]);
                coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Failed { job: j2, reason: FailureKind::Cancelled });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j2).map(|r| r.phase), Some(JobPhase::Cancelled));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recover_detects_snapshot_conflict_and_restores_rejected_ids() {
            struct ConflictStore {
                snapshot: EventLogSnapshot,
            }
            impl EventLogStore for ConflictStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Ok(self.snapshot.clone())
                }
                fn persist_accepted(
                    &mut self,
                    _event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    Ok(())
                }
                fn persist_rejected(
                    &mut self,
                    _id: EventId,
                    _reason: &str,
                ) -> Result<(), StoreError> {
                    Ok(())
                }
            }

            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.map(|wf| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                let started =
                    coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag);
                let checked_conflict = started.ok().map(|acc| {
                    let mut conflict = ConflictStore {
                        snapshot: EventLogSnapshot {
                            accepted: vec![acc.clone()],
                            rejected: vec![acc.id()],
                        },
                    };
                    assert_eq!(conflict.persist_accepted(&acc), Ok(()));
                    assert_eq!(conflict.persist_rejected(acc.id(), "noop"), Ok(()));
                    let res = Coordinator::recover(
                        conflict,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    assert_eq!(res.err(), Some(RuntimeError::SnapshotConflict(acc.id())));
                });
                assert_eq!(checked_conflict, Some(()));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn resolves_pattern_ref_expansion_and_recovers_mid_flight() {
            let mut catalog = InMemoryPatternCatalog::new();
            let pid = PatternId::try_new("core/follow_up".to_owned()).ok();
            let root_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let pat_wf = sequence(vec![CapabilityId::const_new::<2>()]).ok();

            let checked = pid.zip(root_wf).zip(pat_wf).map(|((pid, root_wf), pat_wf)| {
                assert_eq!(
                    catalog.register(Pattern::new(
                        pid.clone(),
                        PatternVersion::const_new::<1>(),
                        pat_wf,
                    )),
                    Ok(())
                );
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), root_wf, Context::empty(), tag,)
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    context_delta: vec!["a".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: pid,
                        version: Some(PatternVersion::const_new::<1>()),
                    }),
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                // Also record one refused worker report before crash.
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // Crash and recover from persisted EventLogStore + ContextStore!
                let persisted_store = coord.store().clone();
                let persisted_contexts = coord.contexts().clone();
                let recovered = Coordinator::recover(
                    persisted_store,
                    catalog,
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    persisted_contexts,
                );
                let recovered_done = recovered.ok().map(|mut coord2| {
                    assert_eq!(coord2.view().event_log().rejected().len(), 1);
                    // AdmitSplice -> CreateJob(2) -> SubmitJob(2).
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord2.worker().dispatched[0].job_id, JobId::const_new::<2>());
                    coord2
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
                    coord2.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: tag,
                        context_delta: vec!["b".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                });
                assert_eq!(recovered_done, Some(()));
            });
            assert_eq!(checked, Some(()));
        }

        struct FailingStore {
            fail_load: bool,
            fail_accept: bool,
            fail_reject: bool,
            snapshot_override: Option<EventLogSnapshot>,
            inner: InMemoryEventLogStore,
        }

        impl FailingStore {
            fn new(fail_load: bool, fail_accept: bool, fail_reject: bool) -> Self {
                Self {
                    fail_load,
                    fail_accept,
                    fail_reject,
                    snapshot_override: None,
                    inner: InMemoryEventLogStore::new(),
                }
            }
        }

        impl EventLogStore for FailingStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                if self.fail_load {
                    return Err(StoreError::Backend("load failed".to_owned()));
                }
                if let Some(snap) = &self.snapshot_override {
                    return Ok(snap.clone());
                }
                self.inner.load_snapshot()
            }

            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                if self.fail_accept {
                    return Err(StoreError::Backend("accept failed".to_owned()));
                }
                self.inner.persist_accepted(event)
            }

            fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
                if self.fail_reject {
                    return Err(StoreError::Backend("reject failed".to_owned()));
                }
                self.inner.persist_rejected(id, reason)
            }
        }

        #[test]
        fn propagates_store_and_context_errors() {
            let load_err = Coordinator::recover(
                FailingStore::new(true, false, false),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                load_err.err(),
                Some(RuntimeError::Store(StoreError::Backend("load failed".to_owned())))
            );

            let max_ctx_id = symbiote_context::ContextId::const_new::<9_223_372_036_854_775_807>();
            let mut full_contexts = ContextStore::<String>::with_start_id(max_ctx_id);
            let _ = full_contexts.intern(Context::empty());
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.zip(Context::try_new(vec!["overflow".to_owned()]).ok()).map(
                |(wf, non_empty)| {
                    let mut ctx_coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        full_contexts,
                    );
                    assert_eq!(
                        ctx_coord.start_session(
                            SessionId::const_new::<1>(),
                            wf.clone(),
                            non_empty,
                            GuardTag::const_new::<1>(),
                        ),
                        Err(RuntimeError::Context(ContextError::LimitExceeded))
                    );

                    let mut fail_acc = Coordinator::new(
                        FailingStore::new(false, true, false),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    assert_eq!(
                        fail_acc.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        ),
                        Err(RuntimeError::Store(StoreError::Backend("accept failed".to_owned())))
                    );
                    assert_eq!(fail_acc.view().session_id(), None);
                    assert!(fail_acc.view().event_log().is_empty());
                    assert_eq!(fail_acc.tick(), Ok(TickOutcome::Idle));
                    assert_eq!(
                        fail_acc
                            .request_cancel(JobId::const_new::<99>())
                            .err()
                            .map(|e| { e.to_string().contains("refused by kernel") }),
                        Some(true)
                    );
                    assert_eq!(fail_acc.view().event_log().rejected().len(), 1);
                    fail_acc.store_mut().fail_reject = true;
                    assert_eq!(
                        fail_acc.request_cancel(JobId::const_new::<99>()),
                        Err(RuntimeError::Store(StoreError::Backend("reject failed".to_owned())))
                    );
                    assert_eq!(fail_acc.view().event_log().rejected().len(), 1);
                },
            );
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn propagates_worker_report_store_errors() {
            let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().map(|wf| {
                let mut w_coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(
                    w_coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                assert!(w_coord.store().load_snapshot().is_ok());
                assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                w_coord.store_mut().fail_accept = true;
                w_coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                assert_eq!(
                    w_coord.tick(),
                    Err(RuntimeError::Store(StoreError::Backend("accept failed".to_owned())))
                );
                assert_eq!(
                    w_coord.view().job(JobId::const_new::<1>()).map(|r| r.phase),
                    Some(JobPhase::Submitted)
                );
                // Clearing the transient store fault replays the retained Started report.
                w_coord.store_mut().fail_accept = false;
                assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    w_coord.view().job(JobId::const_new::<1>()).map(|r| r.phase),
                    Some(JobPhase::Running)
                );

                w_coord.store_mut().fail_reject = true;
                w_coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                assert_eq!(
                    w_coord.tick(),
                    Err(RuntimeError::Store(StoreError::Backend("reject failed".to_owned())))
                );
                assert!(w_coord.view().event_log().rejected().is_empty());
                // Clearing the transient store fault replays the retained refused report.
                w_coord.store_mut().fail_reject = false;
                assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(w_coord.view().event_log().rejected().len(), 1);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn mid_session_persist_failures_leave_state_consistent_with_store() {
            let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().map(|wf| {
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // Fail CreateJob persistence -> no job created, store replay matches live state.
                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(coord.view().event_log().accepted().len(), 1);
                assert_eq!(coord.store().inner.accepted().len(), 1);

                // Recover CreateJob, then fail SubmitJob persistence -> no dispatch, phase stays Created.
                coord.store_mut().fail_accept = false;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let job = JobId::const_new::<2>();
                assert_eq!(coord.view().job(job).map(|r| r.phase), Some(JobPhase::Created));

                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(coord.view().job(job).map(|r| r.phase), Some(JobPhase::Created));
                assert_eq!(coord.worker().dispatched.len(), 0);

                // Recover SubmitJob -> dispatches job; fail request_cancel -> no send_cancel.
                coord.store_mut().fail_accept = false;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.worker().dispatched.len(), 1);

                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.request_cancel(job), Err(RuntimeError::Store(_))));
                assert_eq!(coord.worker().cancelled.len(), 0);
                assert_eq!(coord.view().job(job).map(|r| r.cancel_requested), Some(false));

                // Move InDoubt + RetryEvidence, fail retry_job -> phase stays InDoubt.
                coord.store_mut().fail_accept = false;
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job });
                coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
                        job,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<7>(),
                        ),
                    });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let retry_checked = coord
                    .view()
                    .event_log()
                    .accepted()
                    .last()
                    .map(symbiote_event_log::Accepted::id)
                    .map(|evidence_event| {
                        coord.store_mut().fail_accept = true;
                        assert!(matches!(
                            coord.retry_job(job, evidence_event),
                            Err(RuntimeError::Store(_))
                        ));
                        assert_eq!(coord.view().job(job).map(|r| r.phase), Some(JobPhase::InDoubt));

                        coord.store_mut().fail_accept = false;
                        assert!(coord.retry_job(job, evidence_event).is_ok());
                    });
                assert_eq!(retry_checked, Some(()));

                // Store history replays cleanly to exact live accepted count.
                let replayed =
                    symbiote_kernel::ExecutionState::replay(coord.store().inner.accepted());
                assert_eq!(
                    replayed.map(|st| st.view().event_log().accepted().len()),
                    Ok(coord.view().event_log().accepted().len())
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn propagates_env_and_replay_errors() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.map(|wf| {
                let mut max_env = DeterministicEnv::with_initial_ids(
                    JobId::const_new::<9_223_372_036_854_775_807>(),
                    ScopeInstanceId::const_new::<9_223_372_036_854_775_807>(),
                    symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_807>(),
                );
                max_env.set_producer_next_seq(
                    COORDINATOR_PRODUCER,
                    symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_807>(),
                );
                max_env.set_producer_next_seq(
                    WORKER_PRODUCER,
                    symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_807>(),
                );
                let _ = crate::env::RuntimeEnv::next_event_id(&mut max_env, COORDINATOR_PRODUCER);
                let _ = crate::env::RuntimeEnv::next_event_id(&mut max_env, WORKER_PRODUCER);
                let _ = crate::env::RuntimeEnv::next_job_id(&mut max_env);

                let mut env_coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    max_env,
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    env_coord.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    ),
                    Err(RuntimeError::Env(EnvError::EventSeqExhausted(COORDINATOR_PRODUCER)))
                );
                let retry_err = EventId::try_new(2, 1)
                    .ok()
                    .map(|eid| env_coord.retry_job(JobId::const_new::<1>(), eid));
                assert_eq!(retry_err, Some(Err(RuntimeError::Env(EnvError::JobIdExhausted))));
                env_coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                assert_eq!(
                    env_coord.tick(),
                    Err(RuntimeError::Env(EnvError::EventSeqExhausted(WORKER_PRODUCER)))
                );

                let mut replay_coord = make_coordinator(1);
                let start_acc = replay_coord.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                );
                let checked_replay = start_acc.ok().map(|acc| {
                    let mut bad_store = FailingStore::new(false, false, false);
                    bad_store.snapshot_override = Some(EventLogSnapshot {
                        accepted: vec![acc.clone(), acc],
                        rejected: Vec::new(),
                    });
                    let rec_err = Coordinator::recover(
                        bad_store,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    assert_eq!(
                        rec_err.err(),
                        Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                    );
                });
                assert_eq!(checked_replay, Some(()));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn colliding_runtime_env_skips_persist_rejected_on_repeat_event_ids() {
            struct CollidingEnv {
                inner: DeterministicEnv,
                scripted: VecDeque<EventId>,
            }

            impl crate::env::RuntimeEnv for CollidingEnv {
                fn next_event_id(
                    &mut self,
                    producer: symbiote_event_log::ProducerId,
                ) -> Result<EventId, EnvError> {
                    if let Some(id) = self.scripted.pop_front() {
                        return Ok(id);
                    }
                    self.inner.next_event_id(producer)
                }

                fn next_job_id(&mut self) -> Result<JobId, EnvError> {
                    self.inner.next_job_id()
                }

                fn next_scope_id(&mut self) -> Result<ScopeInstanceId, EnvError> {
                    self.inner.next_scope_id()
                }

                fn next_revision_id(&mut self) -> Result<symbiote_kernel::RevisionId, EnvError> {
                    self.inner.next_revision_id()
                }

                fn diagnostic_timestamp(&self) -> symbiote_event_log::DiagnosticTimestamp {
                    self.inner.diagnostic_timestamp()
                }

                fn advance_past_state(&mut self, view: &symbiote_kernel::ExecutionView<'_>) {
                    self.inner.advance_past_state(view);
                }
            }

            let checked = sequence(vec![CapabilityId::const_new::<1>()])
                .ok()
                .zip(EventId::try_new(1, 1).ok().zip(EventId::try_new(2, 1).ok()))
                .map(|(wf, (e_acc, e_rej))| {
                    let mut inner = DeterministicEnv::new();
                    inner.set_producer_next_seq(
                        COORDINATOR_PRODUCER,
                        symbiote_event_log::LocalSeq::const_new::<2>(),
                    );
                    let mut env = CollidingEnv {
                        inner,
                        // 1:1 accepted by start_session, then reused for coordinator command,
                        // then 2:1 rejected once, then 2:1 reused and 1:1 reused for worker reports.
                        scripted: VecDeque::from([e_acc, e_acc, e_rej, e_rej, e_acc]),
                    };
                    // Exercise forwarding methods on the test wrapper for full coverage.
                    assert!(crate::env::RuntimeEnv::next_job_id(&mut env).is_ok());
                    assert!(crate::env::RuntimeEnv::next_scope_id(&mut env).is_ok());
                    assert!(crate::env::RuntimeEnv::next_revision_id(&mut env).is_ok());
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        env,
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    let tag = GuardTag::const_new::<1>();
                    assert!(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .is_ok()
                    );

                    // Reusing accepted EventId 1:1 returns RuntimeError::Refused (not StoreError::DuplicateEvent).
                    assert_eq!(
                        coord.request_cancel(JobId::const_new::<99>()),
                        Err(RuntimeError::Refused {
                            id: e_acc,
                            refusal: Refusal::RepeatedAcceptedId(e_acc),
                        })
                    );
                    assert_eq!(coord.store().rejected_reasons().len(), 0);

                    // Fresh worker refusal persists 2:1 once; repeating 2:1 and 1:1 returns ReportRefused without persisting.
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.store().rejected_reasons().len(), 1);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.store().rejected_reasons().len(), 1);
                    assert!(coord.view().event_log().contains_accepted(e_acc));
                    assert!(!coord.view().event_log().contains_rejected(e_acc));
                    assert!(coord.view().event_log().contains_rejected(e_rej));

                    // Next tick falls through to DeterministicEnv once scripted IDs drain.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Exercise CollidingEnv::advance_past_state via Coordinator::recover.
                    let recovered = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        CollidingEnv { inner: DeterministicEnv::new(), scripted: VecDeque::new() },
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    );
                    assert!(recovered.is_ok());
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn retires_created_job_on_join_context_overflow() {
            let join_wf = symbiote_atlas::fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok();
            let checked_overflow = join_wf.map(|wf| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // Fork job 1 completes.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Create and submit branch jobs 2 and 3.
                for _ in 0..4 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let left_items: Vec<String> = (0..180).map(|i| format!("l-{i}")).collect();
                let right_items: Vec<String> = (0..120).map(|i| format!("r-{i}")).collect();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: left_items,
                    expansion: None,
                });
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j3,
                    outcome: tag,
                    context_delta: right_items,
                    expansion: None,
                });
                for _ in 0..4 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }

                // Create join job 4 (Created), then tick retires it as Failed(ValidationRejected)
                // without submitting, dispatching, leaking capacity, or looping.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j4 = JobId::const_new::<4>();
                assert_eq!(coord.view().job(j4).map(|r| r.phase), Some(JobPhase::Created));
                let dispatched_before = coord.worker().dispatched.len();

                let fail_tick = coord.tick();
                assert!(matches!(
                    fail_tick,
                    Ok(TickOutcome::Progressed(ref accepted))
                        if matches!(
                            accepted.payload(),
                            Fact::JobFailed {
                                job,
                                reason: FailureKind::ValidationRejected,
                                ..
                            } if *job == j4
                        )
                ));
                assert_eq!(coord.view().job(j4).map(|r| r.phase), Some(JobPhase::Failed));
                assert_eq!(coord.view().admission_count(), 0);
                assert_eq!(coord.worker().dispatched.len(), dispatched_before);
                assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            });
            assert_eq!(checked_overflow, Some(()));
        }

        #[test]
        fn keeps_created_job_on_missing_context_during_submit() {
            let linear_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked_missing = linear_wf.map(|wf| {
                let mut orig = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    orig.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                // CreateJob(1) only.
                assert_eq!(orig.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Recovery with an empty ContextStore fails closed immediately.
                let recovered = Coordinator::recover(
                    orig.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    recovered.err(),
                    Some(RuntimeError::IncompleteContextRecovery(
                        symbiote_context::ContextId::const_new::<1>()
                    ))
                );

                // Defense-in-depth: even if ContextStore loses a key on a live Coordinator,
                // submit_and_dispatch returns MissingContext and preserves Created.
                orig.contexts = ContextStore::new();
                let j1 = JobId::const_new::<1>();
                assert_eq!(
                    orig.tick(),
                    Err(RuntimeError::Kernel(KernelError::MissingContext(
                        symbiote_context::ContextId::const_new::<1>()
                    )))
                );
                assert_eq!(orig.view().job(j1).map(|r| r.phase), Some(JobPhase::Created));
                assert_eq!(orig.view().admission_count(), 0);
                assert_eq!(orig.worker().dispatched.len(), 0);
            });
            assert_eq!(checked_missing, Some(()));
        }

        #[test]
        fn refuses_premature_succeeded_without_killing_non_running_job() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let missing_id = PatternId::try_new("core/absent".to_owned()).ok();
            let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // Phase Created: premature Succeeded with invalid expansion, overflowing delta,
                // or valid delta must be refused without failing the job or interning context.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Created));
                let ctx_count = coord.contexts().len();
                for report in [
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: missing_id.clone(),
                            version: None,
                        }),
                    },
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                        expansion: None,
                    },
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["premature".to_owned()],
                        expansion: None,
                    },
                ] {
                    coord.worker_mut().reports.push_back(report);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Created));
                    assert_eq!(coord.contexts().len(), ctx_count);
                }

                // Phase Submitted: premature Succeeded with invalid payload stays Submitted.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Submitted));
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: missing_id.clone(),
                        version: None,
                    }),
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Submitted));

                // Phase InDoubt: premature Succeeded with overflowing delta stays InDoubt.
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));

                // Job can still reconcile to Running and complete the Session cleanly.
                coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            });
            assert_eq!(checked, Some(()));
        }

        fn overflowing_composite_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
            let child_wf = sequence(vec![CapabilityId::const_new::<50>()]).ok();
            let t1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok();
            let t2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok();
            let t3 = Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                CapabilityId::const_new::<3>(),
            )
            .ok();
            let t4 = child_wf.and_then(|c| {
                Transition::try_composite(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p6],
                    c,
                )
                .ok()
            });
            t1.zip(t2)
                .zip(t3)
                .zip(t4)
                .and_then(|(((t1, t2), t3), t4)| {
                    PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()
                })
                .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
        }

        #[test]
        fn rejects_overflowing_composite_entry_and_preserves_missing_context() {
            let checked = overflowing_composite_join_workflow().map(|wf| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // Run t1 -> emits onto p2 and p3; run t2 (+130) and t3 (+130).
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["seed".to_owned()],
                    expansion: None,
                });
                for _ in 0..6 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: (0..130).map(|i| format!("a-{i}")).collect(),
                    expansion: None,
                });
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j3,
                    outcome: tag,
                    context_delta: (0..130).map(|i| format!("b-{i}")).collect(),
                    expansion: None,
                });
                for _ in 0..4 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }

                // Recovering with an empty ContextStore fails closed immediately.
                let recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    recovered.err(),
                    Some(RuntimeError::IncompleteContextRecovery(
                        symbiote_context::ContextId::const_new::<1>()
                    ))
                );

                // Defense-in-depth: missing context during composite entry preserves ready tokens.
                let saved_contexts = coord.contexts().clone();
                coord.contexts = ContextStore::new();
                assert!(matches!(
                    coord.tick(),
                    Err(RuntimeError::Kernel(KernelError::MissingContext(_)))
                ));
                assert_eq!(coord.view().ready_composite_entries().len(), 1);
                coord.contexts = saved_contexts;

                // Live coordinator rejects overflowing composite entry once without creating child scope.
                let outcome = coord.tick();
                assert!(matches!(
                    outcome,
                    Ok(TickOutcome::Progressed(ref accepted))
                        if matches!(
                            accepted.payload(),
                            Fact::CompositeEntryRejected {
                                parent_scope,
                                transition,
                                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                                ..
                            } if *parent_scope == ROOT_SCOPE_ID
                                && *transition == TransitionId::const_new::<4>()
                        )
                ));
                assert_eq!(coord.view().ready_composite_entries(), Vec::new());
                assert_eq!(coord.view().scope_rollup().len(), 1);
                assert_eq!(coord.tick(), Ok(TickOutcome::Idle));

                // Recovery after CompositeEntryRejected validates all consumed token contexts.
                let recovered_after_reject = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                );
                assert!(recovered_after_reject.is_ok());
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recover_rejects_stale_context_store_before_reallocating_context_id() {
            let wf = symbiote_atlas::fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok();
            let init = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked = wf.zip(init).map(|(wf, init_ctx)| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok()
                );

                // Fork job 1 completes with empty delta so both branches share ContextId(1).
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Create and submit branch jobs 2 (left) and 3 (right).
                for _ in 0..4 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }

                // Take an earlier ContextStore snapshot containing only ContextId(1).
                let stale_contexts = coord.contexts().clone();
                assert_eq!(stale_contexts.len(), 1);

                // Persist left job 2 success under ContextId(2).
                let j2 = JobId::const_new::<2>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: vec!["left-result".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Recovering with stale_contexts lacking ContextId(2) must fail closed
                // instead of allowing right success to re-allocate ContextId(2).
                let stale_rec = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    stale_contexts,
                );
                assert_eq!(
                    stale_rec.err(),
                    Some(RuntimeError::IncompleteContextRecovery(
                        symbiote_context::ContextId::const_new::<2>()
                    ))
                );

                // Recovering with the full ContextStore preserves left-result and joins both branches.
                let full_rec = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                );
                let completed = full_rec.ok().map(|mut rec| {
                    let j3 = JobId::const_new::<3>();
                    rec.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                    rec.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j3,
                        outcome: tag,
                        context_delta: vec!["right-result".to_owned()],
                        expansion: None,
                    });
                    // Started(j3), Succeeded(j3), CreateJob(j4), SubmitJob(j4).
                    for _ in 0..4 {
                        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    assert_eq!(
                        rec.worker().dispatched[0].input.context().items(),
                        &["goal".to_owned(), "left-result".to_owned(), "right-result".to_owned()]
                    );
                });
                assert_eq!(completed, Some(()));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recover_validates_composite_entered_and_exited_contexts() {
            let comp_wf = sequence(vec![CapabilityId::const_new::<1>()])
                .ok()
                .and_then(|child| composite_step(child).ok());
            let checked_comp = comp_wf.map(|wf| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<9>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                // EnterComposite -> CreateJob(1) -> SubmitJob(1).
                for _ in 0..3 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["child-done".to_owned()],
                    expansion: None,
                });
                // Started -> Succeeded -> ExitComposite.
                for _ in 0..3 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                );
                assert_eq!(
                    recovered.ok().map(|mut c| c.tick().map(|o| o.kind())),
                    Some(Ok(TickKind::Completed))
                );
            });
            assert_eq!(checked_comp, Some(()));
        }

        #[test]
        fn preserves_running_job_and_pending_report_on_missing_context_or_store_exhaustion() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let init = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked = wf.zip(init).map(|(wf, init_ctx)| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx, tag)
                        .is_ok()
                );
                // CreateJob(1), SubmitJob(1), Started(1) -> Running.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                // MissingContext during Succeeded must fail closed without killing Running job
                // and retain pending_report until context is restored.
                let saved_contexts = coord.contexts().clone();
                coord.contexts = ContextStore::new();
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["done".to_owned()],
                    expansion: None,
                });
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Kernel(KernelError::MissingContext(
                        symbiote_context::ContextId::const_new::<1>()
                    )))
                );
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                assert!(coord.pending_report.is_some());

                // Restoring ContextStore replays the retained Succeeded report to completion.
                coord.contexts = saved_contexts;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                // ContextStore ID exhaustion during Succeeded also propagates RuntimeError::Context
                // and retains pending_report without turning success into ValidationRejected.
                let max_ctx_id =
                    symbiote_context::ContextId::const_new::<9_223_372_036_854_775_807>();
                let mut exhausted = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::with_start_id(max_ctx_id),
                );
                assert!(
                    exhausted
                        .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                exhausted.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                exhausted.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["needs-new-id".to_owned()],
                    expansion: None,
                });
                assert_eq!(
                    exhausted.tick(),
                    Err(RuntimeError::Context(ContextError::LimitExceeded))
                );
                assert_eq!(exhausted.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                assert!(exhausted.pending_report.is_some());
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn dispatch_rejection_releases_capacity_so_queued_sibling_runs() {
            let wf = symbiote_atlas::fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok();
            let checked = wf.map(|wf| {
                let mut coord = make_coordinator(1);
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // Fork job 1 completes and queues two branch jobs (2 and 3) at capacity 1.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                // Started(j1), Succeeded(j1), CreateJob(j2), CreateJob(j3).
                for _ in 0..4 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }

                // First queued branch job 2 hits DispatchRejected: emits only JobSubmitted on this tick.
                let accepted_before = coord.view().event_log().len();
                coord.worker_mut().reject_dispatch = Some("offline".to_owned());
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
                );
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                assert_eq!(coord.view().event_log().len(), accepted_before + 1);
                assert_eq!(coord.pending_dispatch_failure, Some(j2));
                assert_eq!(coord.view().job(j2).map(|r| r.phase), Some(JobPhase::Submitted));

                // Next tick flushes JobFailed(CapabilityError) and releases admission capacity.
                let flush = coord.tick();
                assert!(matches!(
                    flush,
                    Ok(TickOutcome::Progressed(ref accepted))
                        if matches!(
                            accepted.payload(),
                            Fact::JobFailed {
                                job,
                                reason: FailureKind::CapabilityError,
                                ..
                            } if *job == j2
                        )
                ));
                assert_eq!(coord.pending_dispatch_failure, None);
                assert_eq!(coord.view().job(j2).map(|r| r.phase), Some(JobPhase::Failed));
                assert_eq!(coord.view().admission_count(), 0);

                // Clearing reject_dispatch allows queued sibling job 3 to submit and complete.
                coord.worker_mut().reject_dispatch = None;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j3).map(|r| r.phase), Some(JobPhase::Submitted));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j3,
                    outcome: tag,
                    context_delta: vec!["sibling-ok".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j3).map(|r| r.phase), Some(JobPhase::Succeeded));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn dispatch_rejection_retains_pending_failure_across_transient_store_error() {
            struct CountdownFailStore {
                inner: InMemoryEventLogStore,
                fail_on_accept: usize,
            }

            impl EventLogStore for CountdownFailStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    self.inner.load_snapshot()
                }

                fn persist_accepted(
                    &mut self,
                    event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    if self.fail_on_accept > 0 {
                        self.fail_on_accept -= 1;
                        if self.fail_on_accept == 0 {
                            return Err(StoreError::Backend("transient failure write".to_owned()));
                        }
                    }
                    self.inner.persist_accepted(event)
                }

                fn persist_rejected(
                    &mut self,
                    id: EventId,
                    reason: &str,
                ) -> Result<(), StoreError> {
                    self.inner.persist_rejected(id, reason)
                }
            }

            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.map(|wf| {
                // 1=StartSession, 2=CreateJob, 3=SubmitJob, 4=ReportFailure(FAIL once).
                let mut coord = Coordinator::new(
                    CountdownFailStore { inner: InMemoryEventLogStore::new(), fail_on_accept: 4 },
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker {
                        reject_dispatch: Some("offline".to_owned()),
                        ..MockWorker::default()
                    },
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert!(coord.store().load_snapshot().is_ok());
                if let Ok(eid) = EventId::try_new(9, 1) {
                    assert_eq!(coord.store_mut().persist_rejected(eid, "noop"), Ok(()));
                }
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
                );
                let j1 = JobId::const_new::<1>();
                assert_eq!(coord.pending_dispatch_failure, Some(j1));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Submitted));

                // Next tick tries to flush ReportFailure and hits transient store error #4.
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Store(StoreError::Backend(
                        "transient failure write".to_owned()
                    )))
                );
                assert_eq!(coord.pending_dispatch_failure, Some(j1));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Submitted));

                // Subsequent tick flushes pending_dispatch_failure and releases admission capacity.
                let flush = coord.tick();
                assert!(matches!(
                    flush,
                    Ok(TickOutcome::Progressed(ref accepted))
                        if matches!(
                            accepted.payload(),
                            Fact::JobFailed {
                                job,
                                reason: FailureKind::CapabilityError,
                                ..
                            } if *job == j1
                        )
                ));
                assert_eq!(coord.pending_dispatch_failure, None);
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Failed));
                assert_eq!(coord.view().admission_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn mark_in_doubt_recovers_orphaned_submitted_job_after_crash_and_refuses_created_job() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut before = make_coordinator(1);
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                before
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                    .ok()?;

                // Created job refuses mark_in_doubt.
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(matches!(before.mark_in_doubt(j1), Err(RuntimeError::Refused { .. })));

                // SubmitJob commits, dispatch rejects, then process crashes before next tick.
                before.worker_mut().reject_dispatch = Some("offline".to_owned());
                let expected_err =
                    RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned()));
                assert_eq!(before.tick(), Err(expected_err));
                assert_eq!(before.view().job(j1).map(|r| r.phase), Some(JobPhase::Submitted));

                let mut recovered = Coordinator::recover(
                    before.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;

                // Recovered coordinator marks unowned Submitted job InDoubt, retries, and completes.
                let marked = recovered.mark_in_doubt(j1).ok()?;
                assert!(matches!(marked.payload(), Fact::JobInDoubt { job, .. } if *job == j1));
                assert_eq!(recovered.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));

                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<9>());
                recovered
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
                let evidence_id = match recovered.tick().ok()? {
                    TickOutcome::Progressed(acc) => acc.id(),
                    _ => return None,
                };
                assert!(recovered.retry_job(j1, evidence_id).is_ok());

                let j2 = JobId::const_new::<2>();
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                recovered.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                recovered.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: vec!["recovered".to_owned()],
                    expansion: None,
                });
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn refuses_premature_worker_failed_on_created_job() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.map(|wf| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // CreateJob(1) only; job 1 has never been submitted or dispatched to a worker.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Created));

                for reason in [FailureKind::CapabilityError, FailureKind::Cancelled] {
                    coord.worker_mut().reports.push_back(WorkerReport::Failed { job: j1, reason });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Created));
                }

                // Undispatched job can still submit, execute, and complete cleanly.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn capacity_exceeded_surfaces_terminal_error_and_retains_pending_report() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.map(|wf| {
                // Capacity of 4 accepted events: StartSession, CreateJob, SubmitJob, MarkRunning.
                let mut coord = Coordinator {
                    persisted: super::super::PersistedState::with_max_events(
                        InMemoryEventLogStore::new(),
                        4,
                    ),
                    catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker: MockWorker::default(),
                    env: DeterministicEnv::new(),
                    policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts: ContextStore::<String>::new(),
                    context_sink: super::super::NoopContextSink,
                    pending_report: None,
                    pending_dispatch_failure: None,
                    recovered_jobs: BTreeSet::new(),
                    session_binding: None,
                    run_salt: None,
                    needs_cancel_redelivery: false,
                    persisted_report_metadata: BTreeMap::new(),
                };
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().event_log().len(), 4);
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                // Event #5 hits EventLog capacity before allocating EventId or persisting a rejection:
                // must surface EventLogCapacityExceeded and retain pending_report cleanly.
                let contexts_before = coord.contexts().len();
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["done".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
                assert!(coord.pending_report.is_some());
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                assert_eq!(coord.store().rejected_reasons(), []);
                assert!(coord.view().event_log().rejected().is_empty());
                assert_eq!(coord.contexts().len(), contexts_before);

                // Subsequent ticks and direct coordinator commands fail closed without burning EventIds.
                assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
                assert_eq!(coord.request_cancel(j1), Err(RuntimeError::EventLogCapacityExceeded));
                assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::EventLogCapacityExceeded));
                assert_eq!(
                    coord.record_retry_evidence(
                        j1,
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                    ),
                    Err(RuntimeError::EventLogCapacityExceeded)
                );
                if let Ok(eid) = EventId::try_new(1, 1) {
                    assert_eq!(
                        coord.retry_job(j1, eid),
                        Err(RuntimeError::EventLogCapacityExceeded)
                    );
                }
                assert!(coord.pending_report.is_some());
                assert_eq!(coord.store().rejected_reasons(), []);
                assert!(coord.view().event_log().rejected().is_empty());
                assert_eq!(coord.contexts().len(), contexts_before);
            });
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug)]
        struct SharedOrderStore {
            inner: InMemoryEventLogStore,
            events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        }

        impl EventLogStore for SharedOrderStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                self.inner.load_snapshot()
            }
            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                let label = match event.payload() {
                    Fact::SessionStarted { initial_context_id, .. } => {
                        format!("fact:start:{initial_context_id}")
                    }
                    Fact::JobSucceeded { output_context_id, .. } => {
                        format!("fact:succ:{output_context_id}")
                    }
                    _ => "fact:other".to_owned(),
                };
                self.events.borrow_mut().push(label);
                self.inner.persist_accepted(event)
            }
            fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
                self.inner.persist_rejected(id, reason)
            }
        }

        #[derive(Debug)]
        struct RecordingContextSink {
            events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
            fail_next: bool,
            persisted: Vec<(symbiote_context::ContextId, Context<String>)>,
        }

        impl super::super::ContextStoreSink<String> for RecordingContextSink {
            fn persist_context(
                &mut self,
                id: symbiote_context::ContextId,
                context: &Context<String>,
            ) -> Result<(), StoreError> {
                if self.fail_next {
                    self.fail_next = false;
                    return Err(StoreError::Backend("sink disk full".to_owned()));
                }
                self.events.borrow_mut().push(format!("ctx:{id}"));
                self.persisted.push((id, context.clone()));
                Ok(())
            }
        }

        #[test]
        fn context_sink_persists_before_referencing_fact_and_rolls_back_on_error() {
            use std::cell::RefCell;
            use std::rc::Rc;

            let checked = (|| -> Option<()> {
                let order = Rc::new(RefCell::new(Vec::new()));
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;

                let mut coord = Coordinator::with_context_sink(
                    SharedOrderStore {
                        inner: InMemoryEventLogStore::new(),
                        events: Rc::clone(&order),
                    },
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                    RecordingContextSink {
                        events: Rc::clone(&order),
                        fail_next: true,
                        persisted: Vec::new(),
                    },
                );

                // Failing context sink aborts start_session before mutating contexts or event log.
                assert_eq!(
                    coord.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        init_ctx.clone(),
                        tag,
                    ),
                    Err(RuntimeError::Store(StoreError::Backend("sink disk full".to_owned())))
                );
                assert!(coord.contexts().is_empty());
                assert!(coord.view().event_log().is_empty());

                // Retrying succeeds and persists ctx:1 strictly before fact:start:1.
                assert!(
                    coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok()
                );
                assert_eq!(coord.context_sink().persisted.len(), 1);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["done".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.context_sink.fail_next = true;
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Store(StoreError::Backend("sink disk full".to_owned())))
                );
                assert!(coord.pending_report.is_some());
                assert_eq!(coord.contexts().len(), 1);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let recorded = order.borrow().clone();
                let ctx1 = recorded.iter().position(|s| s == "ctx:1")?;
                let start1 = recorded.iter().position(|s| s == "fact:start:1")?;
                let ctx2 = recorded.iter().position(|s| s == "ctx:2")?;
                let succ2 = recorded.iter().position(|s| s == "fact:succ:2")?;
                assert!(ctx1 < start1);
                assert!(ctx2 < succ2);

                // Recover with an explicit context sink works cleanly.
                let recovered = Coordinator::recover_with_context_sink(
                    coord.store().inner.clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    RecordingContextSink {
                        events: Rc::clone(&order),
                        fail_next: false,
                        persisted: Vec::new(),
                    },
                )
                .ok()?;
                assert_eq!(recovered.context_sink().persisted.len(), 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn truncates_oversized_late_notification_detail_on_utf8_boundary_without_wedging() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // 5 MiB multi-byte UTF-8 detail (exceeding MAX_EVENT_LOG_LINE_BYTES) is truncated
                // cleanly on a UTF-8 char boundary and persists without wedging pending_report.
                let mut huge_detail =
                    "a".repeat(super::super::MAX_LATE_NOTIFICATION_DETAIL_BYTES - 1);
                huge_detail.push('\u{1F680}');
                huge_detail.push_str(&"b".repeat(5 * 1024 * 1024));
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::LateNotification { job: j1, detail: huge_detail });
                let outcome = coord.tick().ok()?;
                assert!(coord.pending_report.is_none());
                match outcome {
                    TickOutcome::Progressed(accepted) => match accepted.payload() {
                        Fact::LateNotificationRecorded { detail, .. } => {
                            assert_eq!(
                                detail.len(),
                                super::super::MAX_LATE_NOTIFICATION_DETAIL_BYTES - 1
                            );
                        }
                        _ => return None,
                    },
                    _ => return None,
                }
                // Next tick proceeds cleanly instead of wedging.
                assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn capacity_prechecks_prevent_context_and_id_mutations_across_entry_points() {
            use crate::env::RuntimeEnv as _;

            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                // 1. start_session at capacity 0 leaves contexts untouched.
                let mut zero_coord = Coordinator {
                    persisted: super::super::PersistedState::with_max_events(
                        InMemoryEventLogStore::new(),
                        0,
                    ),
                    catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker: MockWorker::default(),
                    env: DeterministicEnv::new(),
                    policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts: ContextStore::<String>::new(),
                    context_sink: super::super::NoopContextSink,
                    pending_report: None,
                    pending_dispatch_failure: None,
                    recovered_jobs: BTreeSet::new(),
                    session_binding: None,
                    run_salt: None,
                    needs_cancel_redelivery: false,
                    persisted_report_metadata: BTreeMap::new(),
                };
                let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
                assert_eq!(
                    zero_coord.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        init_ctx.clone(),
                        tag,
                    ),
                    Err(RuntimeError::EventLogCapacityExceeded)
                );
                assert!(zero_coord.contexts().is_empty());

                // 2. CreateJob and retry_job at capacity 1 do not advance env.next_job_id().
                let mut atomic_coord = Coordinator {
                    persisted: super::super::PersistedState::with_max_events(
                        InMemoryEventLogStore::new(),
                        1,
                    ),
                    catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker: MockWorker::default(),
                    env: DeterministicEnv::new(),
                    policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts: ContextStore::<String>::new(),
                    context_sink: super::super::NoopContextSink,
                    pending_report: None,
                    pending_dispatch_failure: None,
                    recovered_jobs: BTreeSet::new(),
                    session_binding: None,
                    run_salt: None,
                    needs_cancel_redelivery: false,
                    persisted_report_metadata: BTreeMap::new(),
                };
                atomic_coord
                    .start_session(SessionId::const_new::<2>(), wf.clone(), init_ctx.clone(), tag)
                    .ok()?;
                assert_eq!(atomic_coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
                assert_eq!(
                    atomic_coord.retry_job(JobId::const_new::<1>(), EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::EventLogCapacityExceeded)
                );
                assert_eq!(atomic_coord.env.next_job_id(), Ok(JobId::const_new::<1>()));

                // 3. EnterComposite at capacity 1 does not intern contexts or advance next_scope_id().
                let comp_wf = composite_step(wf).ok()?;
                let mut comp_coord = Coordinator {
                    persisted: super::super::PersistedState::with_max_events(
                        InMemoryEventLogStore::new(),
                        1,
                    ),
                    catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker: MockWorker::default(),
                    env: DeterministicEnv::new(),
                    policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts: ContextStore::<String>::new(),
                    context_sink: super::super::NoopContextSink,
                    pending_report: None,
                    pending_dispatch_failure: None,
                    recovered_jobs: BTreeSet::new(),
                    session_binding: None,
                    run_salt: None,
                    needs_cancel_redelivery: false,
                    persisted_report_metadata: BTreeMap::new(),
                };
                comp_coord
                    .start_session(SessionId::const_new::<3>(), comp_wf, init_ctx, tag)
                    .ok()?;
                assert_eq!(comp_coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
                assert_eq!(comp_coord.contexts().len(), 1);
                assert_eq!(comp_coord.env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn direct_commands_reject_ahead_of_unflushed_pending_dispatch_failure() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // Capacity 4: StartSession (1), CreateJob (2), SubmitJob (3), plus 1 final slot
                // reserved for flushing JobFailed(CapabilityError) on the next tick.
                let mut coord = Coordinator {
                    persisted: super::super::PersistedState::with_max_events(
                        InMemoryEventLogStore::new(),
                        4,
                    ),
                    catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker: MockWorker {
                        reject_dispatch: Some("worker offline".to_owned()),
                        ..MockWorker::default()
                    },
                    env: DeterministicEnv::new(),
                    policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts: ContextStore::<String>::new(),
                    context_sink: super::super::NoopContextSink,
                    pending_report: None,
                    pending_dispatch_failure: None,
                    recovered_jobs: BTreeSet::new(),
                    session_binding: None,
                    run_salt: None,
                    needs_cancel_redelivery: false,
                    persisted_report_metadata: BTreeMap::new(),
                };
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Worker(WorkerError::DispatchRejected(
                        "worker offline".to_owned()
                    )))
                );
                assert_eq!(coord.pending_dispatch_failure, Some(j1));
                assert_eq!(coord.view().event_log().len(), 3);

                // Direct commands fail closed without consuming the last slot or sending cancel.
                let wf_again = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                assert_eq!(
                    coord.start_session(
                        SessionId::const_new::<2>(),
                        wf_again,
                        Context::try_new(vec!["blocked".to_owned()]).ok()?,
                        tag,
                    ),
                    Err(RuntimeError::PendingDispatchFailure(j1))
                );
                assert_eq!(coord.contexts().len(), 1);
                assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingDispatchFailure(j1)));
                assert_eq!(coord.worker().cancelled.len(), 0);
                assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingDispatchFailure(j1)));
                assert_eq!(
                    coord.retry_job(j1, EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::PendingDispatchFailure(j1))
                );
                assert_eq!(coord.view().event_log().len(), 3);

                // Next tick cleanly flushes CapabilityError into the final event slot.
                let flushed = coord.tick().ok()?;
                assert_eq!(flushed.kind(), TickKind::Progressed);
                assert_eq!(coord.pending_dispatch_failure, None);
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Failed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn schedule_or_diagnose_requires_all_scopes_drained_before_completed() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let t1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok();
            let t2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok();
            let wf = t1
                .zip(t2)
                .and_then(|(a, b)| PetriNet::try_new(vec![p1, p2, p3, p4], vec![a, b]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, vec![p4]).ok());
            let checked = wf.map(|wf| {
                let tag = GuardTag::const_new::<1>();
                let mut coord = make_coordinator(2);
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                // Run T1 so root exit (p2) has a token while Terminal side-branch T2 (p3 -> p4) is still ready.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                assert!(coord.view().is_root_exited());
                assert!(!coord.view().is_all_scopes_drained());
                // Explicit drain gate must return Idle rather than premature Completed.
                assert_eq!(coord.schedule_or_diagnose(), Ok(TickOutcome::Idle));

                // Drain side-branch T2; now schedule_or_diagnose returns Completed.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j2 = JobId::const_new::<2>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(coord.view().is_all_scopes_drained());
                assert!(matches!(coord.schedule_or_diagnose(), Ok(TickOutcome::Completed(_))));
            });
            assert_eq!(checked, Some(()));
        }

        fn seed_state_before_max_revision(
            wf: WorkflowNet<CapabilityId, GuardTag>,
            exp: &WorkflowNet<CapabilityId, GuardTag>,
            ctx_id: symbiote_context::ContextId,
            tag: GuardTag,
        ) -> Option<symbiote_kernel::ExecutionState> {
            let mut state = symbiote_kernel::ExecutionState::new();
            let mut seq = 0u64;
            let mut step = |st: &mut symbiote_kernel::ExecutionState,
                            cmd: symbiote_kernel::Command| {
                seq += 1;
                let eid = EventId::try_new(1, seq).ok()?;
                st.apply(symbiote_event_log::Proposal::new(eid, cmd)).ok()
            };
            let j1 = JobId::const_new::<1>();
            let rev_before_max =
                symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_806>();
            drop(step(
                &mut state,
                symbiote_kernel::Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx_id,
                    entry_outcome: tag,
                    run_salt: None,
                },
            )?);
            drop(step(
                &mut state,
                symbiote_kernel::Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
            )?);
            drop(step(
                &mut state,
                symbiote_kernel::Command::SubmitJob { job: j1, deadline_epoch_ms: None },
            )?);
            drop(step(&mut state, symbiote_kernel::Command::MarkRunning { job: j1 })?);
            let succ1 = step(
                &mut state,
                symbiote_kernel::Command::ReportSuccess {
                    job: j1,
                    outcome: tag,
                    output_context_id: ctx_id,
                    proposed_expansion: Some(exp.clone()),
                },
            )?
            .id();
            drop(step(
                &mut state,
                symbiote_kernel::Command::AdmitSplice {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: succ1,
                    new_revision: rev_before_max,
                },
            )?);
            let next_tid = state.view().ready_atomic_transitions()[0].transition;
            let j2 = JobId::const_new::<2>();
            drop(step(
                &mut state,
                symbiote_kernel::Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j2,
                    transition: next_tid,
                    selected_indices: vec![0],
                },
            )?);
            drop(step(
                &mut state,
                symbiote_kernel::Command::SubmitJob { job: j2, deadline_epoch_ms: None },
            )?);
            drop(step(&mut state, symbiote_kernel::Command::MarkRunning { job: j2 })?);
            drop(step(
                &mut state,
                symbiote_kernel::Command::ReportSuccess {
                    job: j2,
                    outcome: tag,
                    output_context_id: ctx_id,
                    proposed_expansion: Some(exp.clone()),
                },
            )?);
            Some(state)
        }

        #[test]
        fn admit_splice_at_revision_max_retries_after_transient_store_error() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let exp = sequence(vec![CapabilityId::const_new::<2>()]).ok();
            let checked = wf.zip(exp).and_then(|(wf, exp)| {
                let tag = GuardTag::const_new::<1>();
                let rev_before_max =
                    symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_806>();
                let mut contexts = ContextStore::<String>::new();
                let ctx_id = contexts.intern(Context::empty()).ok()?;
                let seed_state = seed_state_before_max_revision(wf, &exp, ctx_id, tag)?;

                let mut store = FailingStore::new(false, false, false);
                for acc in seed_state.event_log().accepted() {
                    store.persist_accepted(acc).ok()?;
                }
                store.fail_accept = true;
                let mut coord = Coordinator::recover(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts,
                )
                .ok()?;

                // Transient store failure during AdmitSplice at RevisionId::MAX must not burn RevisionId::MAX.
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(coord.view().highest_revision(), rev_before_max);
                assert_eq!(coord.view().pending_expansions().len(), 1);

                // Clearing store failure lets retry admit RevisionId::MAX cleanly.
                coord.store_mut().fail_accept = false;
                let admitted = coord.tick();
                assert!(matches!(
                    admitted,
                    Ok(TickOutcome::Progressed(ref acc))
                        if matches!(
                            acc.payload(),
                            Fact::SpliceAdmitted {
                                new_revision,
                                ..
                            } if *new_revision == symbiote_kernel::RevisionId::MAX
                        )
                ));
                assert_eq!(coord.view().highest_revision(), symbiote_kernel::RevisionId::MAX);

                // Next expansion at RevisionId::MAX cleanly emits RevisionSpaceExhausted.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j3 = JobId::const_new::<3>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j3,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::Inline(exp)),
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let rejected = coord.tick();
                assert!(matches!(
                    rejected,
                    Ok(TickOutcome::Progressed(ref acc))
                        if matches!(
                            acc.payload(),
                            Fact::SpliceRejected {
                                reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
                                ..
                            }
                        )
                ));
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recover_rejects_forged_zero_port_composite_entry_context() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let child = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<10>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            let wf = child.and_then(|child_wf| {
                Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::control(p1, None)],
                    vec![p2],
                    child_wf,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            });
            let mut contexts = ContextStore::<String>::new();
            let seed = Context::try_new(vec!["unrelated".to_owned()])
                .ok()
                .and_then(|c| contexts.intern(c).ok());
            let empty = contexts.intern(Context::empty()).ok();
            let checked = wf.zip(seed.zip(empty)).and_then(|(wf, (seed_id, empty_id))| {
                let mut forged = symbiote_kernel::ExecutionState::new();
                for (seq, cmd) in [
                    (
                        1,
                        symbiote_kernel::Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: seed_id,
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ),
                    (
                        2,
                        symbiote_kernel::Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: seed_id,
                        },
                    ),
                ] {
                    drop(
                        forged
                            .apply(symbiote_event_log::Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                cmd,
                            ))
                            .ok()?,
                    );
                }
                let mut store = InMemoryEventLogStore::new();
                for acc in forged.event_log().accepted() {
                    store.persist_accepted(acc).ok()?;
                }
                let recovered = Coordinator::recover(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts,
                );
                assert_eq!(
                    recovered.err(),
                    Some(RuntimeError::Kernel(KernelError::CompositeEntryContextMismatch {
                        expected: Some(empty_id),
                        supplied: seed_id,
                    }))
                );
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Default, Clone)]
        struct DurableMockWorker {
            session: WorkerSessionSlot,
            in_flight: BTreeSet<JobId>,
            reports: VecDeque<WorkerReport<String>>,
            unacked: Option<WorkerReport<String>>,
            acked: Vec<JobId>,
            cancelled: Vec<JobId>,
        }

        impl WorkerPort<String> for DurableMockWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                let _ = self.in_flight.insert(job.job_id);
                Ok(())
            }

            fn send_cancel(&mut self, job: JobId) {
                self.cancelled.push(job);
            }

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                if let Some(report) = self.unacked.take() {
                    return Some(report);
                }
                self.reports.pop_front()
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                if let Some(report) = self.unacked.as_ref() {
                    return Some(report.clone());
                }
                let next = self.reports.pop_front()?;
                if matches!(next, WorkerReport::Succeeded { .. } | WorkerReport::Failed { .. }) {
                    let _ = self.in_flight.remove(&next.job_id());
                }
                self.unacked = Some(next.clone());
                Some(next)
            }

            fn acknowledge_report(&mut self, job: JobId) {
                if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                    self.unacked = None;
                    self.acked.push(job);
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                self.unacked.clone()
            }

            fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                if self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
                    || self.in_flight.contains(&job)
                    || self.reports.iter().any(|r| r.job_id() == job)
                {
                    WorkerJobOwnership::Owned
                } else {
                    WorkerJobOwnership::Unknown
                }
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                self.session.binding()
            }

            fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
                self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
            }
        }

        #[test]
        fn crash_after_failed_terminal_report_persist_redelivers_from_durable_worker() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                let mut before = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                before
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                    .ok()?;
                // CreateJob(1), SubmitJob(1).
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Deliver Started, then a refused premature report, then fail persist on Succeeded.
                before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: None,
                });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(before.worker().acked, vec![j1, j1]);

                // Fail persist_accepted on JobSucceeded: worker MUST NOT be acknowledged.
                before.store_mut().fail_accept = true;
                assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(before.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                assert!(before.worker().unacked.is_some());
                assert_eq!(before.worker().acked.len(), 2);

                // Crash and recover with the same worker while store is healthy again.
                let mut durable_store = before.store().inner.clone();
                let _ = &mut durable_store;
                let durable_worker = before.worker().clone();
                let durable_contexts = before.contexts().clone();
                drop(before);

                let mut after = Coordinator::recover(
                    durable_store,
                    InMemoryPatternCatalog::new(),
                    durable_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    durable_contexts,
                )
                .ok()?;
                assert_eq!(after.worker().job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(after.worker().unacked, None);
                assert_eq!(after.worker().acked.len(), 3);
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                assert!(after.view().is_root_exited());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recovered_coordinator_preserves_owned_running_job_and_marks_unowned_job_in_doubt() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                let mut before = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                before
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                    .ok()?;
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // 1. Recover with worker still owning j1 in flight -> stays Blocked, not InDoubt.
                let mut owned_after = Coordinator::recover(
                    before.store().inner.clone(),
                    InMemoryPatternCatalog::new(),
                    before.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(owned_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(owned_after.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                // 2. Recover with fresh empty worker (WorkerJobOwnership::Unknown) and transient
                //    store fault during MarkInDoubt -> retries and transitions Running -> InDoubt.
                let mut flaky_store = FailingStore::new(false, true, false);
                flaky_store.inner = before.store().inner.clone();
                let mut orphan_after = Coordinator::recover(
                    flaky_store,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert!(matches!(orphan_after.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(orphan_after.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                orphan_after.store_mut().fail_accept = false;
                let marked = orphan_after.tick().ok()?;
                assert!(matches!(
                    marked,
                    TickOutcome::Progressed(ref acc)
                        if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
                ));
                assert_eq!(orphan_after.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                assert_eq!(orphan_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recovered_coordinator_reconciles_unowned_cancel_observed_to_cancelled_without_in_doubt()
        {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                let mut before = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                before
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                    .ok()?;
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(before.request_cancel(j1).ok()?);
                before.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged { job: j1 });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.view().job(j1).map(|r| r.phase), Some(JobPhase::CancelObserved));

                // 1. Recover with worker still owning j1 -> stays Blocked in CancelObserved until
                //    worker delivers its own terminal failure report (e.g. TimedOut).
                let mut owned_after = Coordinator::recover(
                    before.store().inner.clone(),
                    InMemoryPatternCatalog::new(),
                    before.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(owned_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(
                    owned_after.view().job(j1).map(|r| r.phase),
                    Some(JobPhase::CancelObserved)
                );
                owned_after
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
                let timed_out = owned_after.tick().ok()?;
                assert!(matches!(
                    timed_out,
                    TickOutcome::Progressed(ref acc)
                        if matches!(
                            acc.payload(),
                            Fact::JobFailed { job, reason: FailureKind::TimedOut, .. } if *job == j1
                        )
                ));
                assert_eq!(owned_after.view().admission_count(), 0);

                // 2. Recover with fresh empty worker (WorkerJobOwnership::Unknown) and transient
                //    store fault -> retries cleanly and emits Fact::JobCancelled directly without
                //    ever entering InDoubt or violating ObservedCancellationForbidsSuccess.
                let mut flaky_store = FailingStore::new(false, true, false);
                flaky_store.inner = before.store().inner.clone();
                let mut orphan_after = Coordinator::recover(
                    flaky_store,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert!(matches!(orphan_after.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(
                    orphan_after.view().job(j1).map(|r| r.phase),
                    Some(JobPhase::CancelObserved)
                );

                orphan_after.store_mut().fail_accept = false;
                let cancelled = orphan_after.tick().ok()?;
                assert!(matches!(
                    cancelled,
                    TickOutcome::Progressed(ref acc)
                        if matches!(acc.payload(), Fact::JobCancelled { job, .. } if *job == j1)
                ));
                assert_eq!(orphan_after.view().job(j1).map(|r| r.phase), Some(JobPhase::Cancelled));
                assert_eq!(orphan_after.view().admission_count(), 0);
                assert!(
                    !orphan_after
                        .view()
                        .event_log()
                        .accepted()
                        .iter()
                        .any(|acc| matches!(acc.payload(), Fact::JobInDoubt { .. }))
                );
                assert_eq!(orphan_after.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        mod mark_in_doubt {
            use super::*;

            #[test]
            fn rejects_mark_in_doubt_while_pending_report_or_worker_owns_job() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    // 1. Buffered pending_report (non-owning MockWorker after StoreError).
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf.clone(),
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    // Created job refuses mark_in_doubt via kernel.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert!(matches!(coord.mark_in_doubt(j1), Err(RuntimeError::Refused { .. })));

                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["buffered".to_owned()],
                        expansion: None,
                    });
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    assert!(coord.pending_report.is_some());
                    coord.store_mut().fail_accept = false;

                    // Must fail closed with PendingWorkerReport so buffered JobSucceeded is preserved.
                    assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                    // 2. Worker-owned job (DurableMockWorker with unpolled JobSucceeded).
                    let mut owned_coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        owned_coord
                            .start_session(
                                SessionId::const_new::<2>(),
                                wf.clone(),
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    owned_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    owned_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["owned".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(owned_coord.worker().job_ownership(j1), WorkerJobOwnership::Owned);

                    assert_eq!(
                        owned_coord.mark_in_doubt(j1),
                        Err(RuntimeError::WorkerStillOwnsJob(j1))
                    );
                    assert_eq!(
                        owned_coord.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Running)
                    );
                    assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        owned_coord.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Succeeded)
                    );
                    assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn blocks_on_pending_dispatch_failure_and_clears_recovered_jobs_after_persist() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    // 1. Pending dispatch failure blocks mark_in_doubt before kernel admission.
                    let mut fail_dispatch = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        MockWorker {
                            reject_dispatch: Some("offline".to_owned()),
                            ..MockWorker::default()
                        },
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        fail_dispatch
                            .start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(fail_dispatch.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert!(matches!(fail_dispatch.tick(), Err(RuntimeError::Worker(_))));
                    assert_eq!(
                        fail_dispatch.mark_in_doubt(j1),
                        Err(RuntimeError::PendingDispatchFailure(j1))
                    );

                    // 4. Recovered unowned job: store failure rolls back, success clears recovered_jobs
                    //    so ReconcileRunning stays Running on subsequent ticks instead of re-entering InDoubt.
                    let mut rec_store = FailingStore::new(false, false, false);
                    rec_store.inner = fail_dispatch.store().clone();
                    rec_store.fail_accept = true;
                    let mut recovered = Coordinator::recover(
                        rec_store,
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        fail_dispatch.contexts().clone(),
                    )
                    .ok()?;
                    assert!(matches!(recovered.mark_in_doubt(j1), Err(RuntimeError::Store(_))));
                    assert_eq!(
                        recovered.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Submitted)
                    );

                    recovered.store_mut().fail_accept = false;
                    let marked = recovered.mark_in_doubt(j1).ok()?;
                    assert!(matches!(marked.payload(), Fact::JobInDoubt { job, .. } if *job == j1));
                    assert_eq!(recovered.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                    recovered.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(recovered.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    // If mark_in_doubt failed to clear recovered_jobs, this tick would emit JobInDoubt!
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                    assert_eq!(recovered.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod retry_job {
            use super::*;

            #[test]
            fn rejects_retry_job_while_pending_report_awaits_flush_and_preserves_reconciliation() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(coord.mark_in_doubt(j1).ok()?);
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<77>());
                    let ev_acc = coord.record_retry_evidence(j1, evidence).ok()?;

                    // WorkerReport::Reconciled hits transient StoreError and buffers in pending_report.
                    coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    assert!(coord.pending_report.is_some());
                    coord.store_mut().fail_accept = false;

                    // retry_job must fail closed with PendingWorkerReport without superseding j1
                    // or allocating replacement JobId 2.
                    assert_eq!(
                        coord.retry_job(j1, ev_acc.id()),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                    assert_eq!(coord.view().job(JobId::const_new::<2>()), None);

                    // Flushing pending_report via tick reconciles j1 back to Running and completes.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["reconciled".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod record_retry_evidence {
            use super::*;

            #[test]
            fn persists_evidence_for_in_doubt_job_and_enforces_preconditions() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .ok()?,
                    );
                    // CreateJob + SubmitJob -> Job 1 is Submitted.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let j1 = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());

                    // Non-InDoubt job is refused cleanly by the kernel.
                    assert!(matches!(
                        coord.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::Refused { .. })
                    ));

                    // Mark InDoubt, test store failure rollback, then succeed and retry.
                    assert!(coord.mark_in_doubt(j1).is_ok());
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(
                        coord.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::Store(_))
                    ));
                    coord.store_mut().fail_accept = false;
                    let recorded = coord.record_retry_evidence(j1, evidence).ok()?;
                    assert!(matches!(
                        recorded.payload(),
                        Fact::RetryEvidenceRecorded { job, evidence: recorded_ev, .. }
                            if *job == j1 && *recorded_ev == evidence
                    ));
                    assert_eq!(coord.view().retry_evidence(j1, recorded.id()), Some(&evidence));
                    assert!(coord.retry_job(j1, recorded.id()).is_ok());

                    // Pending dispatch failure blocks record_retry_evidence until flushed.
                    let failing_worker = MockWorker {
                        reject_dispatch: Some("offline".to_owned()),
                        ..MockWorker::default()
                    };
                    let mut fail_coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        failing_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    let wf2 = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    drop(
                        fail_coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf2,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .ok()?,
                    );
                    assert_eq!(fail_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert!(matches!(fail_coord.tick(), Err(RuntimeError::Worker(_))));
                    assert_eq!(
                        fail_coord.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::PendingDispatchFailure(j1))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_record_retry_evidence_while_pending_report_awaits_flush() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());
                    let mut pending_coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        pending_coord
                            .start_session(
                                SessionId::const_new::<2>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .ok()?,
                    );
                    assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert!(pending_coord.mark_in_doubt(j1).is_ok());
                    pending_coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Reconciled { job: j1 });
                    pending_coord.store_mut().fail_accept = true;
                    assert!(matches!(pending_coord.tick(), Err(RuntimeError::Store(_))));
                    pending_coord.store_mut().fail_accept = false;
                    assert_eq!(
                        pending_coord.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(
                        pending_coord.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::InDoubt)
                    );
                    assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        pending_coord.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Running)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_record_retry_evidence_and_retry_job_while_worker_still_owns_job() {
                struct OwnedInDoubtWorker {
                    reports: VecDeque<WorkerReport<String>>,
                    owned_job: Option<JobId>,
                }

                impl WorkerPort<String> for OwnedInDoubtWorker {
                    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                        self.owned_job = Some(job.job_id);
                        Ok(())
                    }

                    fn send_cancel(&mut self, _job: JobId) {}

                    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                        self.reports.pop_front()
                    }

                    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                        if self.owned_job == Some(job) {
                            WorkerJobOwnership::Owned
                        } else {
                            WorkerJobOwnership::Unknown
                        }
                    }
                }

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>());

                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        OwnedInDoubtWorker { reports: VecDeque::new(), owned_job: None },
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Worker reports InDoubt + RetryEvidence while still retaining ownership of j1.
                    coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));

                    // Direct record_retry_evidence must fail closed without consuming an EventId.
                    let events_before = coord.view().event_log().accepted().len();
                    let rejected_before = coord.view().event_log().rejected().len();
                    assert_eq!(
                        coord.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::WorkerStillOwnsJob(j1))
                    );
                    assert_eq!(coord.view().event_log().accepted().len(), events_before);
                    assert_eq!(coord.view().event_log().rejected().len(), rejected_before);

                    // Even after WorkerReport::RetryEvidence persists evidence, retry_job must
                    // fail closed while worker still owns j1 without leaking JobId 2.
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
                    let TickOutcome::Progressed(ev_acc) = coord.tick().ok()? else {
                        return None;
                    };
                    assert_eq!(
                        coord.retry_job(j1, ev_acc.id()),
                        Err(RuntimeError::WorkerStillOwnsJob(j1))
                    );
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                    assert_eq!(coord.view().job(j2), None);

                    // Once worker releases ownership, retry_job succeeds with replacement JobId 2.
                    coord.worker_mut().owned_job = None;
                    let retried = coord.retry_job(j1, ev_acc.id()).ok()?;
                    assert!(matches!(
                        retried.payload(),
                        Fact::JobRetried { superseded, replacement, .. }
                            if *superseded == j1 && *replacement == j2
                    ));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Retried));
                    assert_eq!(coord.view().job(j2).map(|r| r.phase), Some(JobPhase::Created));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod request_cancel {
            use super::*;

            #[test]
            fn blocks_request_cancel_while_premature_cancel_ack_refusal_awaits_flush() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    // Premature CancelAcknowledged hits transient refusal persistence failure.
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    coord.store_mut().fail_reject = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    assert!(coord.pending_report.is_some());
                    coord.store_mut().fail_reject = false;

                    // request_cancel must fail closed without notifying worker or mutating state.
                    assert_eq!(
                        coord.request_cancel(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(coord.worker().cancelled, Vec::new());
                    assert_eq!(coord.view().job(j1).map(|r| r.cancel_requested), Some(false));

                    // Flushing first preserves the CancelNotRequested refusal, then allows
                    // request_cancel and a racing Succeeded report to complete cleanly.
                    let expected_refusal =
                        Refusal::DomainRejected(KernelError::CancelNotRequested(j1)).to_string();
                    assert!(matches!(
                        coord.tick(),
                        Ok(TickOutcome::ReportRefused { ref reason, .. })
                            if *reason == expected_refusal
                    ));
                    assert!(coord.request_cancel(j1).is_ok());
                    assert_eq!(coord.worker().cancelled, vec![j1]);
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["race-won".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod start_session {
            use super::*;

            #[test]
            fn rejects_dirty_unbound_ordered_worker_before_persisting_session_started() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;
                    let mut worker = crate::OrderedWorkerPort::new(DurableMockWorker::default());
                    worker.restore_job_seq(JobId::const_new::<1>(), crate::JobReportSeq::INITIAL);

                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    assert_eq!(
                        coord.start_session(SessionId::const_new::<77>(), wf, seed, tag),
                        Err(RuntimeError::DirtyUnboundWorker { expected: None })
                    );
                    assert!(coord.store().is_empty());
                    assert_eq!(coord.contexts().len(), 0);
                    assert_eq!(coord.session_binding(), None);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn blocks_start_session_while_pre_start_report_refusal_awaits_flush() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.store_mut().fail_reject = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    coord.store_mut().fail_reject = false;

                    assert_eq!(
                        coord.start_session(
                            SessionId::const_new::<1>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        ),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(coord.view().session_id(), None);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert!(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .is_ok()
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn start_session_rejects_non_empty_store_even_after_unstarted_refusal() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;

                    let mut first = make_coordinator(1);
                    drop(
                        first
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf.clone(),
                                seed.clone(),
                                tag,
                            )
                            .ok()?,
                    );
                    let existing_store = first.store().clone();

                    let mut fresh = Coordinator::new(
                        existing_store,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    // Record a rejected worker report on the unstarted coordinator so
                    // `log.rejected()` becomes non-empty while `log.is_empty()` stays true.
                    fresh
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                    assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert!(!fresh.view().event_log().rejected().is_empty());

                    // Fresh start_session must STILL detect the unseen accepted history in store.
                    assert_eq!(
                        fresh.start_session(
                            SessionId::const_new::<2>(),
                            wf.clone(),
                            seed.clone(),
                            tag,
                        ),
                        Err(RuntimeError::StoreNotEmpty)
                    );

                    // Rejected-only store seeded with 1:1 must NOT bypass StoreNotEmpty even when
                    // an unstarted fresh coordinator duplicates rejected 1:1 via request_cancel first.
                    let mut rej_only = InMemoryEventLogStore::new();
                    rej_only.persist_rejected(EventId::try_new(1, 1).ok()?, "prior").ok()?;
                    let mut fresh_rej = Coordinator::new(
                        rej_only,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    assert!(matches!(
                        fresh_rej.request_cancel(JobId::const_new::<99>()),
                        Err(RuntimeError::Refused { id, .. }) if id == EventId::try_new(1, 1).ok()?
                    ));
                    assert_eq!(
                        fresh_rej.start_session(SessionId::const_new::<1>(), wf, seed, tag),
                        Err(RuntimeError::StoreNotEmpty)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        pub(in crate::coordinator) mod recover {
            use super::*;

            #[test]
            fn redelivers_outstanding_cancels_and_skips_observed_or_terminal_jobs() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    // 1. Running job with persisted CancelRequested -> recover redelivers send_cancel.
                    let mut before = make_coordinator(1);
                    drop(
                        before
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf.clone(),
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(before.request_cancel(j1).ok()?);

                    let recovered = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(recovered.worker().cancelled, vec![j1]);

                    // 2. While CancelObserved or Cancelled is persisted, recover STILL redelivers
                    //    send_cancel so a retained pre-cancel worker snapshot cannot execute
                    //    queued work; once Succeeded wins a cancel race, send_cancel is skipped.
                    before
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        before.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::CancelObserved)
                    );
                    let recovered_observed = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(recovered_observed.worker().cancelled, vec![j1]);

                    before.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::Cancelled,
                    });
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(before.view().job(j1).map(|r| r.phase), Some(JobPhase::Cancelled));
                    let recovered_cancelled = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(recovered_cancelled.worker().cancelled, vec![j1]);

                    // 3. Submitted job with persisted CancelRequested also redelivers send_cancel.
                    let mut sub_before = make_coordinator(1);
                    drop(
                        sub_before
                            .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(sub_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(sub_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(sub_before.request_cancel(j1).ok()?);
                    let recovered_sub = Coordinator::recover(
                        sub_before.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        sub_before.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(recovered_sub.worker().cancelled, vec![j1]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn worker_mut_replacement_redelivers_outstanding_cancels_before_polling() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();

                    let mut coord =
                        make_running_durable_session(SessionId::const_new::<61>(), "g")?;
                    let pre_cancel_worker = coord.worker().clone();
                    drop(coord.request_cancel(j1).ok()?);
                    assert_eq!(coord.worker().cancelled, vec![j1]);

                    // Swapping in a retained pre-cancel worker from the same Session must
                    // redeliver send_cancel at the start of tick before polling queued work.
                    *coord.worker_mut() = pre_cancel_worker;
                    assert_eq!(coord.worker().cancelled, Vec::new());
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                    assert_eq!(coord.worker().cancelled, vec![j1]);

                    // Subsequent tick without another worker_mut does not resend cancel.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                    assert_eq!(coord.worker().cancelled, vec![j1]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn recovers_unacknowledged_worker_report_into_direct_command_guard() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<21>());
                    let mut coord =
                        make_running_durable_session(SessionId::const_new::<62>(), "g")?;
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    // Simulate poll_durable_report succeeded before crash/persist failure.
                    assert_eq!(
                        coord.worker_mut().poll_durable_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j1 })
                    );

                    // Direct command guard detects unacknowledged report even when pending_report is None.
                    assert_eq!(
                        coord.request_cancel(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );

                    // Recovering with the retained worker re-seeds pending_report and blocks
                    // direct commands ahead of the first recovered tick.
                    let mut recovered = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        coord.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(
                        recovered.request_cancel(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(
                        recovered.mark_in_doubt(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(
                        recovered.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(
                        recovered.retry_job(j1, EventId::try_new(1, 1).ok()?),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert!(recovered.request_cancel(j1).is_ok());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn reconciles_already_persisted_cancel_ack_and_terminal_reports_on_recovery() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();

                    // 1. Crash window between persisting CancelAcknowledged and calling
                    //    acknowledge_report: recovery acknowledges CancelAcknowledged cleanly
                    //    so next tick processes queued Failed(Cancelled) with zero refusals.
                    let mut c1 = make_running_durable_session(SessionId::const_new::<63>(), "g1")?;
                    drop(c1.request_cancel(j1).ok()?);
                    c1.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    c1.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::Cancelled,
                    });
                    let mut worker_before_ack = c1.worker().clone();
                    assert_eq!(
                        worker_before_ack.poll_durable_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j1 })
                    );
                    assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(c1.view().job(j1).map(|r| r.phase), Some(JobPhase::CancelObserved));

                    let mut rec1 = Coordinator::recover(
                        c1.store().clone(),
                        InMemoryPatternCatalog::new(),
                        worker_before_ack,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c1.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec1.worker().unacknowledged_report(), None);
                    assert_eq!(rec1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(rec1.view().job(j1).map(|r| r.phase), Some(JobPhase::Cancelled));
                    assert_eq!(rec1.store().rejected_reasons(), &[]);

                    // 2. Crash window between persisting JobSucceeded and acknowledge_report.
                    let mut c2 = make_running_durable_session(SessionId::const_new::<64>(), "g2")?;
                    let succ = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["done".to_owned()],
                        expansion: None,
                    };
                    c2.worker_mut().reports.push_back(succ.clone());
                    let mut w2_before_ack = c2.worker().clone();
                    assert_eq!(w2_before_ack.poll_durable_report(), Some(succ));
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let mut rec2 = Coordinator::recover(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w2_before_ack,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec2.worker().unacknowledged_report(), None);
                    assert_eq!(rec2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    assert_eq!(rec2.store().rejected_reasons(), &[]);

                    // 3. Crash window between persisting JobFailed(TimedOut) and acknowledge_report.
                    let mut c3 = make_running_durable_session(SessionId::const_new::<65>(), "g3")?;
                    let failed = WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut };
                    c3.worker_mut().reports.push_back(failed.clone());
                    let mut w3_before_ack = c3.worker().clone();
                    assert_eq!(w3_before_ack.poll_durable_report(), Some(failed));
                    assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let mut rec3 = Coordinator::recover(
                        c3.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w3_before_ack,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c3.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec3.worker().unacknowledged_report(), None);
                    assert_eq!(rec3.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                    assert_eq!(rec3.store().rejected_reasons(), &[]);

                    // 4. Stale mismatched report (CancelAcknowledged after JobSucceeded) is NOT
                    //    auto-acknowledged and still surfaces as ReportRefused.
                    let mut w2_stale = c2.worker().clone();
                    w2_stale.reports.push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    assert_eq!(
                        w2_stale.poll_durable_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j1 })
                    );
                    let mut rec_stale = Coordinator::recover(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w2_stale,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec_stale.worker().unacknowledged_report().is_some());
                    assert_eq!(rec_stale.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn reconciles_validation_rejected_success_and_worker_mut_hot_swap() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();

                    // Crash window after Succeeded translated to JobFailed(ValidationRejected)
                    // (missing PatternRef) before acknowledge_report.
                    let mut c5 = make_running_durable_session(SessionId::const_new::<66>(), "g5")?;
                    let missing_ref = ExpansionProposal::PatternRef {
                        id: PatternId::try_new("missing/ref".to_owned()).ok()?,
                        version: None,
                    };
                    let invalid_succ = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["bad".to_owned()],
                        expansion: Some(missing_ref),
                    };
                    c5.worker_mut().reports.push_back(invalid_succ.clone());
                    let mut w5_before_ack = c5.worker().clone();
                    assert_eq!(w5_before_ack.poll_durable_report(), Some(invalid_succ));
                    assert_eq!(c5.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(c5.view().job(j1).map(|r| r.phase), Some(JobPhase::Failed));

                    let mut rec5 = Coordinator::recover(
                        c5.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w5_before_ack.clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c5.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec5.worker().unacknowledged_report(), None);
                    assert_eq!(rec5.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                    assert_eq!(rec5.store().rejected_reasons(), &[]);

                    // Hot-swapping a crash-before-ack worker via worker_mut also reconciles
                    // before polling so no spurious refusal is emitted.
                    *c5.worker_mut() = w5_before_ack;
                    assert_eq!(c5.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                    assert_eq!(c5.worker().unacknowledged_report(), None);
                    assert_eq!(c5.store().rejected_reasons(), &[]);

                    // Distinct valid stale Succeeded after ValidationRejected must NOT be
                    // silently acknowledged on recovery; it must surface as ReportRefused.
                    let mut w5_stale_valid = c5.worker().clone();
                    let stale_valid = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    };
                    w5_stale_valid.reports.push_back(stale_valid.clone());
                    assert_eq!(w5_stale_valid.poll_durable_report(), Some(stale_valid));
                    let mut rec_stale_valid = Coordinator::recover(
                        c5.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w5_stale_valid,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c5.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec_stale_valid.worker().unacknowledged_report().is_some());
                    assert_eq!(
                        rec_stale_valid.tick().map(|o| o.kind()),
                        Ok(TickKind::ReportRefused)
                    );
                    assert_eq!(rec_stale_valid.store().rejected_reasons().len(), 1);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn reconciles_only_exact_pattern_ref_expansion_on_recovery() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut catalog = InMemoryPatternCatalog::new();
                    let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
                    let child_a = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                    let child_b = sequence(vec![CapabilityId::const_new::<3>()]).ok()?;
                    catalog
                        .register(Pattern::new(
                            pid_a.clone(),
                            PatternVersion::const_new::<1>(),
                            child_a,
                        ))
                        .ok()?;
                    catalog
                        .register(Pattern::new(
                            pid_b.clone(),
                            PatternVersion::const_new::<1>(),
                            child_b,
                        ))
                        .ok()?;

                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        catalog.clone(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<67>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let succ_a = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: None }),
                    };
                    coord.worker_mut().reports.push_back(succ_a.clone());
                    let mut w_same = coord.worker().clone();
                    assert_eq!(w_same.poll_durable_report(), Some(succ_a));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Exact matching PatternRef reconciles cleanly with zero refusals.
                    let rec_same = Coordinator::recover(
                        coord.store().clone(),
                        catalog.clone(),
                        w_same,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec_same.worker().unacknowledged_report(), None);

                    // Distinct PatternRef (pat/b != pat/a) is NOT auto-acknowledged and refuses.
                    let mut w_diff = coord.worker().clone();
                    let succ_b = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef { id: pid_b, version: None }),
                    };
                    w_diff.reports.push_back(succ_b.clone());
                    assert_eq!(w_diff.poll_durable_report(), Some(succ_b));
                    let mut rec_diff = Coordinator::recover(
                        coord.store().clone(),
                        catalog,
                        w_diff,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec_diff.worker().unacknowledged_report().is_some());
                    assert_eq!(rec_diff.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn distinguishes_identical_workflow_pattern_refs_and_inline_on_recovery() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut catalog = InMemoryPatternCatalog::new();
                    let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
                    let shared_child = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                    catalog
                        .register(Pattern::new(
                            pid_a.clone(),
                            PatternVersion::const_new::<1>(),
                            shared_child.clone(),
                        ))
                        .ok()?;
                    catalog
                        .register(Pattern::new(
                            pid_b.clone(),
                            PatternVersion::const_new::<1>(),
                            shared_child.clone(),
                        ))
                        .ok()?;

                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        catalog.clone(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<68>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let succ_a = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: None }),
                    };
                    coord.worker_mut().reports.push_back(succ_a);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // pat/b resolves to the identical workflow, yet must NOT be auto-acknowledged.
                    for mismatch in [
                        WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["ok".to_owned()],
                            expansion: Some(ExpansionProposal::PatternRef {
                                id: pid_b.clone(),
                                version: None,
                            }),
                        },
                        WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["ok".to_owned()],
                            expansion: Some(ExpansionProposal::Inline(shared_child.clone())),
                        },
                    ] {
                        let mut w_other = coord.worker().clone();
                        w_other.reports.push_back(mismatch.clone());
                        assert_eq!(w_other.poll_durable_report(), Some(mismatch));
                        let mut rec = Coordinator::recover(
                            coord.store().clone(),
                            catalog.clone(),
                            w_other,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                        )
                        .ok()?;
                        assert!(rec.worker().unacknowledged_report().is_some());
                        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    }
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn distinguishes_validation_rejected_causes_and_recognizes_context_sink_fallback() {
                struct PermanentOversizeSink {
                    reject_non_empty: bool,
                }

                impl crate::event_store::ContextStoreSink<String> for PermanentOversizeSink {
                    fn persist_context(
                        &mut self,
                        _id: symbiote_context::ContextId,
                        context: &Context<String>,
                    ) -> Result<(), StoreError> {
                        if self.reject_non_empty && !context.items().is_empty() {
                            return Err(StoreError::RecordTooLarge { actual: 9999, limit: 1024 });
                        }
                        Ok(())
                    }
                }

                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();

                    // 1. Distinct missing PatternRefs must not match each other's ValidationRejected.
                    let mut c1 = make_running_durable_session(SessionId::const_new::<69>(), "v1")?;
                    let missing_a = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["bad".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: PatternId::try_new("missing/a".to_owned()).ok()?,
                            version: None,
                        }),
                    };
                    let missing_b = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["bad".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: PatternId::try_new("missing/b".to_owned()).ok()?,
                            version: None,
                        }),
                    };
                    c1.worker_mut().reports.push_back(missing_a);
                    assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let mut w_other_missing = c1.worker().clone();
                    w_other_missing.reports.push_back(missing_b.clone());
                    assert_eq!(w_other_missing.poll_durable_report(), Some(missing_b));
                    let mut rec_other = Coordinator::recover(
                        c1.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w_other_missing,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c1.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec_other.worker().unacknowledged_report().is_some());
                    assert_eq!(rec_other.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                    // 2. Permanent context-sink RecordTooLarge fallback IS recognized on recovery.
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut c2 = Coordinator::with_context_sink(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                        PermanentOversizeSink { reject_non_empty: true },
                    );
                    drop(
                        c2.start_session(SessionId::const_new::<70>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    c2.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let oversized_succ = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["too-large".to_owned()],
                        expansion: None,
                    };
                    c2.worker_mut().reports.push_back(oversized_succ.clone());
                    let mut w_before_ack = c2.worker().clone();
                    assert_eq!(w_before_ack.poll_durable_report(), Some(oversized_succ));
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(c2.view().job(j1).map(|r| r.phase), Some(JobPhase::Failed));

                    let rec_perm = Coordinator::recover_with_context_sink(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w_before_ack,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                        PermanentOversizeSink { reject_non_empty: false },
                    )
                    .ok()?;
                    assert_eq!(rec_perm.worker().unacknowledged_report(), None);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn reconciles_persisted_started_and_reconciled_idempotently() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                    // 1. Crash after persisting JobRunning (Started) + CancelRequested before ack.
                    let mut c1 = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        c1.start_session(SessionId::const_new::<68>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    c1.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    let mut w1_unacked = c1.worker().clone();
                    assert_eq!(
                        w1_unacked.poll_durable_report(),
                        Some(WorkerReport::Started { job: j1 })
                    );
                    assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(c1.request_cancel(j1).ok()?);
                    let rec1 = Coordinator::recover(
                        c1.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w1_unacked,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c1.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec1.worker().unacknowledged_report(), None);
                    assert_eq!(rec1.store().rejected_reasons(), &[]);

                    // 2. Crash after Reconciled (InDoubt -> Running): Reconciled reconciles
                    //    idempotently, while stale Started is NOT auto-acknowledged.
                    let mut c2 = make_running_durable_session(SessionId::const_new::<69>(), "g")?;
                    c2.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    c2.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                    let mut w3_rec = c2.worker().clone();
                    assert_eq!(
                        w3_rec.poll_durable_report(),
                        Some(WorkerReport::Reconciled { job: j1 })
                    );
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let rec3 = Coordinator::recover(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w3_rec,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec3.worker().unacknowledged_report(), None);

                    let mut w3_stale_started = c2.worker().clone();
                    w3_stale_started.reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(
                        w3_stale_started.poll_durable_report(),
                        Some(WorkerReport::Started { job: j1 })
                    );
                    let mut rec3_stale = Coordinator::recover(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w3_stale_started,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec3_stale.worker().unacknowledged_report().is_some());
                    assert_eq!(rec3_stale.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn reconciles_persisted_retry_evidence_idempotently() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let mut c2 = make_running_durable_session(SessionId::const_new::<70>(), "g")?;
                    c2.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let ev1 =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                    let ev2 =
                        RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>());
                    c2.worker_mut()
                        .reports
                        .push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev1 });
                    let mut w2_same = c2.worker().clone();
                    assert_eq!(
                        w2_same.poll_durable_report(),
                        Some(WorkerReport::RetryEvidence { job: j1, evidence: ev1 })
                    );
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let count_before = c2.view().event_log().accepted().len();

                    // Identical RetryEvidence reconciles without duplicating Fact::RetryEvidenceRecorded.
                    let rec2_same = Coordinator::recover(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w2_same,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec2_same.worker().unacknowledged_report(), None);
                    assert_eq!(rec2_same.view().event_log().accepted().len(), count_before);

                    // Distinct RetryEvidence is NOT auto-acknowledged and still records cleanly.
                    let mut w2_diff = c2.worker().clone();
                    w2_diff
                        .reports
                        .push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev2 });
                    assert_eq!(
                        w2_diff.poll_durable_report(),
                        Some(WorkerReport::RetryEvidence { job: j1, evidence: ev2 })
                    );
                    let mut rec2_diff = Coordinator::recover(
                        c2.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w2_diff,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        c2.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec2_diff.worker().unacknowledged_report().is_some());
                    assert_eq!(rec2_diff.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_dirty_unbound_worker_on_start_session_tick_and_recover() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    // Dirty unbound worker holding an unacknowledged report from foreign work.
                    let mut dirty = DurableMockWorker::default();
                    dirty.reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["foreign".to_owned()],
                        expansion: None,
                    });
                    assert!(dirty.poll_durable_report().is_some());
                    assert_eq!(dirty.session_binding(), None);

                    // Unstarted Coordinator rejects both tick and start_session without writing EventLogStore.
                    let mut unstarted = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        dirty.clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    assert_eq!(
                        unstarted.tick(),
                        Err(RuntimeError::DirtyUnboundWorker { expected: None })
                    );
                    assert_eq!(
                        unstarted.start_session(
                            SessionId::const_new::<70>(),
                            wf,
                            Context::empty(),
                            tag,
                        ),
                        Err(RuntimeError::DirtyUnboundWorker { expected: None })
                    );
                    assert_eq!(unstarted.store().accepted(), []);
                    assert_eq!(unstarted.worker().session_binding(), None);

                    // Coordinator::recover rejects dirty unbound worker with expected SessionBinding.
                    let running = make_running_durable_session(SessionId::const_new::<71>(), "g")?;
                    let expected = running.session_binding()?;
                    let rec_err = Coordinator::recover(
                        running.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        dirty,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        running.contexts().clone(),
                    );
                    assert_eq!(
                        rec_err.err(),
                        Some(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_cross_session_worker_across_recover_worker_mut_and_unstarted_coord() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    // Exercise both distinct SessionIds (41 vs 42) and equal SessionIds (42 vs 42)
                    // with different initial Contexts.
                    for session_a in [SessionId::const_new::<41>(), SessionId::const_new::<42>()] {
                        let mut a = make_running_durable_session(session_a, "goal-A")?;
                        a.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["result-A".to_owned()],
                            expansion: None,
                        });
                        assert!(matches!(
                            a.worker_mut().poll_durable_report(),
                            Some(WorkerReport::Succeeded { job, .. }) if job == j1
                        ));
                        let binding_a = a.session_binding()?;
                        assert_eq!(a.worker().session_binding(), Some(binding_a));

                        let mut b =
                            make_running_durable_session(SessionId::const_new::<42>(), "goal-B")?;
                        drop(b.request_cancel(j1).ok()?);
                        let binding_b = b.session_binding()?;
                        assert_ne!(binding_a, binding_b);

                        let foreign_worker = a.worker().clone();
                        let expected_mismatch = RuntimeError::WorkerSessionMismatch {
                            expected: Some(binding_b),
                            actual: binding_a,
                        };
                        let mismatch = Coordinator::recover(
                            b.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            foreign_worker.clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                        );
                        assert_eq!(mismatch.err(), Some(expected_mismatch.clone()));

                        let mut b_rec = Coordinator::recover(
                            b.store().clone(),
                            InMemoryPatternCatalog::new(),
                            DurableMockWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                        )
                        .ok()?;
                        *b_rec.worker_mut() = foreign_worker.clone();
                        assert_eq!(b_rec.tick(), Err(expected_mismatch.clone()));
                        assert_eq!(b_rec.request_cancel(j1), Err(expected_mismatch.clone()));
                        assert_eq!(b_rec.mark_in_doubt(j1), Err(expected_mismatch));
                        assert!(b_rec.worker().unacked.is_some());
                        assert_eq!(b_rec.worker().acked, vec![j1]);
                        assert_eq!(b_rec.worker().cancelled, Vec::new());

                        let mut unstarted = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            foreign_worker.clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::new(),
                        );
                        let expected_unstarted = RuntimeError::WorkerSessionMismatch {
                            expected: None,
                            actual: binding_a,
                        };
                        assert_eq!(unstarted.tick(), Err(expected_unstarted.clone()));
                        assert_eq!(
                            unstarted.start_session(
                                SessionId::const_new::<99>(),
                                wf.clone(),
                                Context::empty(),
                                tag,
                            ),
                            Err(expected_unstarted)
                        );

                        let mut a_rec = Coordinator::recover(
                            a.store().clone(),
                            InMemoryPatternCatalog::new(),
                            foreign_worker,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            a.contexts().clone(),
                        )
                        .ok()?;
                        assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                        assert_eq!(a_rec.worker().acked, vec![j1, j1]);
                    }
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[derive(Debug, Clone)]
            pub(in crate::coordinator) struct EqCountingItem {
                value: u32,
                eq_count: std::sync::Arc<core::sync::atomic::AtomicUsize>,
            }

            impl PartialEq for EqCountingItem {
                fn eq(&self, other: &Self) -> bool {
                    self.eq_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                    self.value == other.value
                }
            }

            impl Eq for EqCountingItem {}

            impl core::hash::Hash for EqCountingItem {
                fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                    self.value.hash(state);
                }
            }

            impl symbiote_context::ContextItemBytes for EqCountingItem {
                fn context_item_bytes(&self) -> usize {
                    core::mem::size_of::<u32>()
                }
            }

            #[derive(Debug, Default)]
            pub(in crate::coordinator) struct EqCountingWorker {
                pub(in crate::coordinator) dispatched: Vec<DispatchedJob<EqCountingItem>>,
                reports: VecDeque<WorkerReport<EqCountingItem>>,
            }

            impl WorkerPort<EqCountingItem> for EqCountingWorker {
                fn dispatch(
                    &mut self,
                    job: DispatchedJob<EqCountingItem>,
                ) -> Result<(), WorkerError> {
                    self.dispatched.push(job);
                    Ok(())
                }

                fn send_cancel(&mut self, _job: JobId) {}

                fn poll_report(&mut self) -> Option<WorkerReport<EqCountingItem>> {
                    self.reports.pop_front()
                }
            }

            fn build_prefix_fork_join_workflow(
                prefix_steps: usize,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let mut places = Vec::new();
                let mut transitions = Vec::new();
                let mut next_place = 1u16;
                let mut next_tr = 1u16;
                let mut alloc_place = || -> Option<PlaceId> {
                    let p = PlaceId::try_new(next_place).ok()?;
                    next_place = next_place.checked_add(1)?;
                    places.push(p);
                    Some(p)
                };
                let mut alloc_tr = || -> Option<TransitionId> {
                    let t = TransitionId::try_new(next_tr).ok()?;
                    next_tr = next_tr.checked_add(1)?;
                    Some(t)
                };
                let p_entry = alloc_place()?;
                let mut cursor = p_entry;
                for _ in 0..prefix_steps {
                    let p_next = alloc_place()?;
                    let tr_id = alloc_tr()?;
                    let tr = Transition::try_atomic(
                        tr_id,
                        vec![InputPort::dependency(cursor, None)],
                        vec![p_next],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    transitions.push(tr);
                    cursor = p_next;
                }
                let p_left_in = alloc_place()?;
                let p_right_in = alloc_place()?;
                let p_left_out = alloc_place()?;
                let p_right_out = alloc_place()?;
                let p_exit = alloc_place()?;
                let fork_tr = Transition::try_atomic(
                    alloc_tr()?,
                    vec![InputPort::dependency(cursor, None)],
                    vec![p_left_in, p_right_in],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let left_tr = Transition::try_atomic(
                    alloc_tr()?,
                    vec![InputPort::dependency(p_left_in, None)],
                    vec![p_left_out],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let right_tr = Transition::try_atomic(
                    alloc_tr()?,
                    vec![InputPort::dependency(p_right_in, None)],
                    vec![p_right_out],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let join_tr = Transition::try_atomic(
                    alloc_tr()?,
                    vec![
                        InputPort::dependency(p_left_out, None),
                        InputPort::dependency(p_right_out, None),
                    ],
                    vec![p_exit],
                    CapabilityId::const_new::<4>(),
                )
                .ok()?;
                transitions.extend([fork_tr, left_tr, right_tr, join_tr]);
                let net = PetriNet::try_new(places, transitions).ok()?;
                WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok()
            }

            pub(in crate::coordinator) fn run_prefix_fork_join_to_created_join(
                prefix_steps: usize,
            ) -> Option<(
                InMemoryEventLogStore,
                ContextStore<EqCountingItem>,
                JobId,
                std::sync::Arc<core::sync::atomic::AtomicUsize>,
            )> {
                let eq_count = std::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
                let wf = build_prefix_fork_join_workflow(prefix_steps)?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    EqCountingWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<EqCountingItem>::new(),
                );
                let seed = Context::try_new(vec![EqCountingItem {
                    value: 0,
                    eq_count: std::sync::Arc::clone(&eq_count),
                }])
                .ok()?;
                drop(coord.start_session(SessionId::const_new::<91>(), wf, seed, tag).ok()?);
                let total_pre_join_jobs = prefix_steps + 3;
                let mut next_val = 1u32;
                let mut dispatched_idx = 0usize;
                for _ in 0..(total_pre_join_jobs * 4) {
                    if coord.worker().dispatched.len() > dispatched_idx {
                        let job = coord.worker().dispatched[dispatched_idx].job_id;
                        dispatched_idx += 1;
                        let item = EqCountingItem {
                            value: next_val,
                            eq_count: std::sync::Arc::clone(&eq_count),
                        };
                        next_val += 1;
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job,
                            outcome: tag,
                            context_delta: vec![item],
                            expansion: None,
                        });
                    }
                    drop(coord.tick().ok()?);
                }
                // One more tick creates the 2-branch join job without dispatching it yet.
                let join_job = loop {
                    let out = coord.tick().ok()?;
                    if let TickOutcome::Progressed(acc) = out
                        && let Fact::JobCreated { job, .. } = acc.payload()
                        && job.as_u64() > u64::try_from(total_pre_join_jobs).ok()?
                    {
                        break *job;
                    }
                };
                Some((coord.store().clone(), coord.contexts().clone(), join_job, eq_count))
            }

            #[test]
            fn retains_verified_provenance_cache_across_recovery() {
                let checked = (|| -> Option<()> {
                    let (store, contexts, join_job, eq_count) =
                        run_prefix_fork_join_to_created_join(3)?;
                    let mut recovered = Coordinator::recover(
                        store,
                        InMemoryPatternCatalog::new(),
                        EqCountingWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        contexts,
                    )
                    .ok()?;

                    eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(eq_count.load(core::sync::atomic::Ordering::SeqCst), 0);
                    let dispatched = recovered.worker().dispatched.first()?;
                    assert_eq!(dispatched.job_id, join_job);
                    let recovered_input = dispatched.input.context().clone();

                    let unchecked = symbiote_kernel::ExecutionState::replay(
                        recovered.view().event_log().accepted(),
                    )
                    .ok()?;
                    eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                    let unchecked_input =
                        unchecked.derive_effective_input(join_job, recovered.contexts()).ok()?;
                    assert!(eq_count.load(core::sync::atomic::Ordering::SeqCst) > 0);
                    assert_eq!(recovered_input, *unchecked_input.context());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn preserves_error_precedence_for_valid_conflict_structural_error_and_tampered_context()
            {
                struct StaticSnapshotStore(EventLogSnapshot);

                impl EventLogStore for StaticSnapshotStore {
                    fn persist_accepted(
                        &mut self,
                        _event: &symbiote_event_log::Accepted<Fact>,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    fn persist_rejected(
                        &mut self,
                        _event_id: EventId,
                        _reason: &str,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                        Ok(self.0.clone())
                    }
                }

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = make_coordinator(1);
                    let acc = coord
                        .start_session(
                            SessionId::const_new::<92>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?;

                    // 1. Valid contexts + conflicting rejected ID fails with SnapshotConflict.
                    let conflict_with_ctx = StaticSnapshotStore(EventLogSnapshot {
                        accepted: vec![acc.clone()],
                        rejected: vec![acc.id()],
                    });
                    let res_conflict = Coordinator::recover(
                        conflict_with_ctx,
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    );
                    assert_eq!(res_conflict.err(), Some(RuntimeError::SnapshotConflict(acc.id())));

                    // 2. Missing context on Fact 0 + structural duplicate SessionStarted on Fact 1
                    // preserves structural KernelError precedence over IncompleteContextRecovery.
                    let mut env2 = DeterministicEnv::new();
                    let _ = crate::env::RuntimeEnv::next_event_id(&mut env2, COORDINATOR_PRODUCER);
                    let mut coord2 = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        env2,
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    let dup_acc = coord2
                        .start_session(SessionId::const_new::<93>(), wf, Context::empty(), tag)
                        .ok()?;
                    let structural_and_missing = StaticSnapshotStore(EventLogSnapshot {
                        accepted: vec![acc.clone(), dup_acc.clone()],
                        rejected: Vec::new(),
                    });
                    let res_structural = Coordinator::recover(
                        structural_and_missing,
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    assert_eq!(
                        res_structural.err(),
                        Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                    );

                    // 3. Structural error with valid contexts surfaces directly from replay_with_contexts.
                    let structural_with_ctx = StaticSnapshotStore(EventLogSnapshot {
                        accepted: vec![acc, dup_acc],
                        rejected: Vec::new(),
                    });
                    let res_direct = Coordinator::recover(
                        structural_with_ctx,
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    );
                    assert_eq!(
                        res_direct.err(),
                        Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn snapshot_conflict_precedes_non_monotonic_job_output_during_recovery() {
                use symbiote_context::ContextId;

                struct StaticSnapshotStore(EventLogSnapshot);

                impl EventLogStore for StaticSnapshotStore {
                    fn persist_accepted(
                        &mut self,
                        _event: &symbiote_event_log::Accepted<Fact>,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    fn persist_rejected(
                        &mut self,
                        _event_id: EventId,
                        _reason: &str,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                        Ok(self.0.clone())
                    }
                }

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = make_coordinator(1);
                    let start = coord
                        .start_session(
                            SessionId::const_new::<94>(),
                            wf,
                            Context::try_new(vec!["a".to_owned()]).ok()?,
                            tag,
                        )
                        .ok()?;
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["b".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let accepted = coord.view().event_log().accepted().to_vec();
                    let bad_contexts = ContextStore::from_entries([
                        (ContextId::const_new::<1>(), Context::try_new(vec!["a".to_owned()]).ok()?),
                        (
                            ContextId::const_new::<2>(),
                            Context::try_new(vec!["bad".to_owned()]).ok()?,
                        ),
                    ])
                    .ok()?;

                    // SnapshotConflict must take precedence over JobOutputNotMonotonic.
                    let both_broken = StaticSnapshotStore(EventLogSnapshot {
                        accepted: accepted.clone(),
                        rejected: vec![start.id()],
                    });
                    let res_conflict = Coordinator::recover(
                        both_broken,
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        bad_contexts.clone(),
                    );
                    assert_eq!(
                        res_conflict.err(),
                        Some(RuntimeError::SnapshotConflict(start.id()))
                    );

                    // Without the rejected-ID collision, JobOutputNotMonotonic surfaces cleanly.
                    let non_mono_only =
                        StaticSnapshotStore(EventLogSnapshot { accepted, rejected: Vec::new() });
                    let res_non_mono = Coordinator::recover(
                        non_mono_only,
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        bad_contexts,
                    );
                    assert_eq!(
                        res_non_mono.err(),
                        Some(RuntimeError::Kernel(KernelError::JobOutputNotMonotonic {
                            job: j1,
                            output_context_id: ContextId::const_new::<2>(),
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        type DurableCoord = Coordinator<
            String,
            InMemoryEventLogStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            DurableMockWorker,
            DeterministicEnv,
        >;

        fn make_running_durable_session(session: SessionId, goal: &str) -> Option<DurableCoord> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                DurableMockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(session, wf, Context::try_new(vec![goal.to_owned()]).ok()?, tag)
                    .ok()?,
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            Some(coord)
        }

        mod verify_worker_binding {
            use super::*;

            #[test]
            fn checks_compatibility_without_consuming_worker() {
                let checked = (|| -> Option<()> {
                    let a = make_running_durable_session(SessionId::const_new::<80>(), "goal-A")?;
                    let b = make_running_durable_session(SessionId::const_new::<81>(), "goal-B")?;
                    let binding_a = a.session_binding()?;
                    let binding_b = b.session_binding()?;

                    assert_eq!(
                        DurableCoord::verify_worker_binding(a.store(), a.contexts(), a.worker()),
                        Ok(Some(binding_a))
                    );
                    assert_eq!(
                        DurableCoord::verify_worker_binding(b.store(), b.contexts(), a.worker()),
                        Err(RuntimeError::WorkerSessionMismatch {
                            expected: Some(binding_b),
                            actual: binding_a,
                        })
                    );
                    assert_eq!(
                        DurableCoord::verify_worker_binding(
                            &InMemoryEventLogStore::new(),
                            &ContextStore::new(),
                            &DurableMockWorker::default(),
                        ),
                        Ok(None)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod try_recover {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::*;

            struct DropSpyWorker {
                inner: DurableMockWorker,
                drops: Arc<AtomicUsize>,
            }

            impl Drop for DropSpyWorker {
                fn drop(&mut self) {
                    let _ = self.drops.fetch_add(1, Ordering::SeqCst);
                }
            }

            impl WorkerPort<String> for DropSpyWorker {
                fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                    self.inner.dispatch(job)
                }

                fn send_cancel(&mut self, job: JobId) {
                    self.inner.send_cancel(job);
                }

                fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_report()
                }

                fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_durable_report()
                }

                fn acknowledge_report(&mut self, job: JobId) {
                    self.inner.acknowledge_report(job);
                }

                fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                    self.inner.unacknowledged_report()
                }

                fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                    self.inner.job_ownership(job)
                }

                fn session_binding(&self) -> Option<SessionBinding> {
                    self.inner.session_binding()
                }

                fn retention_state(&self) -> crate::domain::WorkerRetentionState {
                    self.inner.retention_state()
                }

                fn bind_session(
                    &mut self,
                    binding: SessionBinding,
                ) -> Result<(), WorkerSessionError> {
                    self.inner.bind_session(binding)
                }
            }

            #[test]
            fn preserves_foreign_worker_without_dropping_on_binding_mismatch() {
                let checked = (|| -> Option<()> {
                    let a = make_running_durable_session(SessionId::const_new::<82>(), "goal-A")?;
                    let b = make_running_durable_session(SessionId::const_new::<83>(), "goal-B")?;
                    let binding_a = a.session_binding()?;
                    let binding_b = b.session_binding()?;

                    let drops = Arc::new(AtomicUsize::new(0));
                    let spy =
                        DropSpyWorker { inner: a.worker().clone(), drops: Arc::clone(&drops) };

                    let res = Coordinator::try_recover(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        spy,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                    );
                    let Err((returned_worker, err)) = res else {
                        return None;
                    };
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    assert_eq!(
                        err,
                        RuntimeError::WorkerSessionMismatch {
                            expected: Some(binding_b),
                            actual: binding_a,
                        }
                    );
                    // Returned worker can still recover its own Session A cleanly.
                    let rec_a = Coordinator::try_recover(
                        a.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        returned_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        a.contexts().clone(),
                    );
                    assert!(rec_a.is_ok());
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    drop(rec_a);
                    assert_eq!(drops.load(Ordering::SeqCst), 1);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod try_recover_with_context_sink {
            use super::*;

            #[derive(Debug, Clone, PartialEq, Eq)]
            struct CollidingItem(u32);

            impl core::hash::Hash for CollidingItem {
                fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                    state.write_u8(0);
                }
            }

            impl symbiote_context::ContextItemBytes for CollidingItem {
                fn context_item_bytes(&self) -> usize {
                    4
                }
            }

            #[derive(Default, Clone)]
            struct CollidingDurableWorker {
                reports: VecDeque<WorkerReport<CollidingItem>>,
                unacked: Option<WorkerReport<CollidingItem>>,
                session: crate::domain::WorkerSessionSlot,
            }

            impl WorkerPort<CollidingItem> for CollidingDurableWorker {
                fn dispatch(
                    &mut self,
                    _job: DispatchedJob<CollidingItem>,
                ) -> Result<(), WorkerError> {
                    Ok(())
                }

                fn send_cancel(&mut self, _job: JobId) {}

                fn poll_report(&mut self) -> Option<WorkerReport<CollidingItem>> {
                    if let Some(rep) = self.unacked.take() {
                        return Some(rep);
                    }
                    self.reports.pop_front()
                }

                fn poll_durable_report(&mut self) -> Option<WorkerReport<CollidingItem>> {
                    if let Some(rep) = self.unacked.as_ref() {
                        return Some(rep.clone());
                    }
                    let next = self.reports.pop_front()?;
                    self.unacked = Some(next.clone());
                    Some(next)
                }

                fn acknowledge_report(&mut self, job: JobId) {
                    if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                        self.unacked = None;
                    }
                }

                fn unacknowledged_report(&self) -> Option<WorkerReport<CollidingItem>> {
                    self.unacked.clone()
                }

                fn session_binding(&self) -> Option<SessionBinding> {
                    self.session.binding()
                }

                fn bind_session(
                    &mut self,
                    binding: SessionBinding,
                ) -> Result<(), crate::domain::WorkerSessionError> {
                    self.session
                        .bind_or_verify(binding)
                        .map_err(crate::domain::WorkerSessionError::AlreadyBound)
                }
            }

            #[cfg(feature = "serde")]
            #[test]
            fn reopened_file_store_distinguishes_identical_workflow_pattern_refs_and_inline() {
                use symbiote_atlas::{Pattern, PatternId, PatternVersion};

                let checked = (|| -> Option<()> {
                    let (j1, tag) = (JobId::const_new::<1>(), GuardTag::const_new::<1>());
                    let mut catalog = InMemoryPatternCatalog::new();
                    let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
                    let shared = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                    let v1 = PatternVersion::const_new::<1>();
                    catalog.register(Pattern::new(pid_a.clone(), v1, shared.clone())).ok()?;
                    catalog.register(Pattern::new(pid_b.clone(), v1, shared.clone())).ok()?;

                    let dir = std::env::temp_dir()
                        .join(format!("symbiote-pass46-file-expansion-id-{}", std::process::id()));
                    drop(std::fs::remove_dir_all(&dir));
                    let persistence = crate::SessionPersistence::open(&dir).ok()?;
                    let policy =
                        || SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
                    let (ev_store, ctx_log, ctx_store) = persistence.open_session_logs().ok()?;
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut coord = Coordinator::with_context_sink(
                        ev_store,
                        catalog.clone(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        policy(),
                        ctx_store,
                        ctx_log,
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<168>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    for _ in 0..2 {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    let succ = |exp| WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: Some(exp),
                    };
                    let succ_a = succ(ExpansionProposal::PatternRef { id: pid_a, version: None });
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(succ_a.clone());
                    for _ in 0..2 {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    let base_worker = coord.worker().clone();
                    drop(coord);

                    for mismatch in [
                        succ(ExpansionProposal::PatternRef { id: pid_b, version: None }),
                        succ(ExpansionProposal::Inline(shared)),
                    ] {
                        let (s, cl, cs) = persistence.open_session_logs().ok()?;
                        let mut w = base_worker.clone();
                        w.unacked = Some(mismatch);
                        let mut rec = Coordinator::try_recover_with_context_sink(
                            s,
                            catalog.clone(),
                            w,
                            DeterministicEnv::new(),
                            policy(),
                            cs,
                            cl,
                        )
                        .ok()?;
                        assert!(rec.worker().unacknowledged_report().is_some());
                        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    }

                    let (s, cl, cs) = persistence.open_session_logs().ok()?;
                    let mut w_same = base_worker;
                    w_same.unacked = Some(succ_a);
                    let rec_same = Coordinator::try_recover_with_context_sink(
                        s,
                        catalog,
                        w_same,
                        DeterministicEnv::new(),
                        policy(),
                        cs,
                        cl,
                    )
                    .ok()?;
                    assert_eq!(rec_same.worker().unacknowledged_report(), None);
                    drop(rec_same);
                    drop(std::fs::remove_dir_all(&dir));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_hash_colliding_context_delta_even_when_report_digest_matches() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let rep_one = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![CollidingItem(1)],
                        expansion: None,
                    };
                    let rep_two = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![CollidingItem(2)],
                        expansion: None,
                    };
                    // Confirm exact hash collision on the 128-bit digest.
                    assert_eq!(
                        super::super::super::compute_worker_report_digest(&rep_one),
                        super::super::super::compute_worker_report_digest(&rep_two)
                    );

                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        CollidingDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<CollidingItem>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<145>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(rep_one.clone());
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Distinct hash-colliding payload [CollidingItem(2)] MUST NOT be auto-acknowledged.
                    let mut w_colliding = coord.worker().clone();
                    w_colliding.unacked = Some(rep_two);
                    let mut rec_colliding = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w_colliding,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::NoopContextSink,
                    )
                    .ok()?;
                    assert!(rec_colliding.worker().unacknowledged_report().is_some());
                    assert_eq!(rec_colliding.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                    // Exact equal payload [CollidingItem(1)] IS acknowledged cleanly on recovery.
                    let mut w_exact = coord.worker().clone();
                    w_exact.unacked = Some(rep_one);
                    let rec_exact = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        w_exact,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::NoopContextSink,
                    )
                    .ok()?;
                    assert_eq!(rec_exact.worker().unacknowledged_report(), None);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn fences_superseded_retried_job_on_recovery() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<55>());
                    let mut coord = make_coordinator(1);
                    drop(
                        coord
                            .start_session(SessionId::const_new::<144>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(coord.mark_in_doubt(j1).ok()?);
                    let ev = coord.record_retry_evidence(j1, evidence).ok()?;
                    drop(coord.retry_job(j1, ev.id()).ok()?);
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Retried));

                    let recovered = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::NoopContextSink,
                    )
                    .ok()?;
                    assert_eq!(recovered.worker().cancelled, vec![j1]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn fences_failed_after_cancel_observed_on_recovery_and_worker_swap() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = make_coordinator(1);
                    drop(
                        coord
                            .start_session(SessionId::const_new::<143>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(coord.request_cancel(j1).ok()?);
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Failed));

                    let recovered = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::NoopContextSink,
                    )
                    .ok()?;
                    assert_eq!(recovered.worker().cancelled, vec![j1]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn captures_unresolved_unacknowledged_success_across_pre_tick_worker_replacement() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<141>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["survived".to_owned()],
                        expansion: None,
                    });
                    // Fail persistence of Succeeded so worker retains unacknowledged report.
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    assert!(coord.worker().unacknowledged_report().is_some());

                    let binding = coord.session_binding()?;
                    let mut recovered = Coordinator::try_recover_with_context_sink(
                        coord.store().inner.clone(),
                        InMemoryPatternCatalog::new(),
                        coord.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::NoopContextSink,
                    )
                    .ok()?;

                    // Replace recovered worker with an empty same-session worker BEFORE first tick.
                    let mut empty_worker = DurableMockWorker::default();
                    assert_eq!(empty_worker.bind_session(binding), Ok(()));
                    *recovered.worker_mut() = empty_worker;

                    // Direct command MUST still fail closed with PendingWorkerReport(j1).
                    assert_eq!(
                        recovered.mark_in_doubt(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    // First tick MUST persist the captured Succeeded report instead of marking InDoubt.
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        recovered.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Succeeded)
                    );
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn returns_foreign_worker_without_dropping() {
                use std::sync::Arc;
                use std::sync::atomic::{AtomicUsize, Ordering};

                struct DropSpyWorker {
                    inner: DurableMockWorker,
                    drops: Arc<AtomicUsize>,
                }

                impl Drop for DropSpyWorker {
                    fn drop(&mut self) {
                        let _ = self.drops.fetch_add(1, Ordering::SeqCst);
                    }
                }

                impl WorkerPort<String> for DropSpyWorker {
                    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                        self.inner.dispatch(job)
                    }

                    fn send_cancel(&mut self, job: JobId) {
                        self.inner.send_cancel(job);
                    }

                    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                        self.inner.poll_report()
                    }

                    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                        self.inner.poll_durable_report()
                    }

                    fn acknowledge_report(&mut self, job: JobId) {
                        self.inner.acknowledge_report(job);
                    }

                    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                        self.inner.unacknowledged_report()
                    }

                    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                        self.inner.job_ownership(job)
                    }

                    fn session_binding(&self) -> Option<SessionBinding> {
                        self.inner.session_binding()
                    }

                    fn retention_state(&self) -> crate::domain::WorkerRetentionState {
                        self.inner.retention_state()
                    }

                    fn bind_session(
                        &mut self,
                        binding: SessionBinding,
                    ) -> Result<(), WorkerSessionError> {
                        self.inner.bind_session(binding)
                    }
                }

                let checked = (|| -> Option<()> {
                    let a = make_running_durable_session(SessionId::const_new::<82>(), "goal-A")?;
                    let b = make_running_durable_session(SessionId::const_new::<83>(), "goal-B")?;
                    let binding_a = a.session_binding()?;
                    let binding_b = b.session_binding()?;

                    let drops = Arc::new(AtomicUsize::new(0));
                    let foreign =
                        DropSpyWorker { inner: a.worker().clone(), drops: Arc::clone(&drops) };
                    let mismatch = Coordinator::try_recover_with_context_sink(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        foreign,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    );
                    let Err((returned_worker, err)) = mismatch else {
                        return None;
                    };
                    assert_eq!(
                        err,
                        RuntimeError::WorkerSessionMismatch {
                            expected: Some(binding_b),
                            actual: binding_a,
                        }
                    );
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    assert_eq!(returned_worker.session_binding(), Some(binding_a));

                    let recovered_a = Coordinator::try_recover_with_context_sink(
                        a.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        returned_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        a.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    );
                    assert!(recovered_a.is_ok());
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn restores_persisted_cursor_past_refused_reports_for_fresh_ordered_worker() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();

                    // Permanently refused Started(seq=2) advances durable cursor to 3.
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(MockWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    assert!(
                        coord
                            .start_session(SessionId::const_new::<84>(), wf, Context::empty(), tag)
                            .is_ok()
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                            seq: crate::JobReportSeq::const_new::<1>(),
                            report: WorkerReport::Started { job: j1 },
                        }),
                        Ok(())
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                            seq: crate::JobReportSeq::const_new::<2>(),
                            report: WorkerReport::Started { job: j1 },
                        }),
                        Ok(())
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                    let mut rec = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(MockWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    )
                    .ok()?;
                    assert_eq!(
                        rec.worker().orderer().next_expected_seq(j1),
                        Some(crate::JobReportSeq::const_new::<3>())
                    );
                    assert_eq!(
                        rec.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                            seq: crate::JobReportSeq::const_new::<3>(),
                            report: WorkerReport::Succeeded {
                                job: j1,
                                outcome: tag,
                                context_delta: vec!["ok".to_owned()],
                                expansion: None,
                            },
                        }),
                        Ok(())
                    );
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn restores_persisted_cursor_past_capped_dropped_reports_for_fresh_ordered_worker() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut coord2 = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(MockWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    assert!(
                        coord2
                            .start_session(SessionId::const_new::<85>(), wf, Context::empty(), tag)
                            .is_ok()
                    );
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord2.worker_mut().enqueue_sequenced_report(
                            crate::SequencedWorkerReport {
                                seq: crate::JobReportSeq::const_new::<1>(),
                                report: WorkerReport::Failed {
                                    job: j1,
                                    reason: FailureKind::TimedOut,
                                },
                            }
                        ),
                        Ok(())
                    );
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let cap = symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64;
                    for s in 2u64..=(cap + 1) {
                        assert_eq!(
                            coord2.worker_mut().enqueue_sequenced_report(
                                crate::SequencedWorkerReport {
                                    seq: crate::JobReportSeq::try_new(s).ok()?,
                                    report: WorkerReport::LateNotification {
                                        job: j1,
                                        detail: format!("late-{s}"),
                                    },
                                }
                            ),
                            Ok(())
                        );
                        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    // Next LateNotification exceeds MAX_LATE_NOTIFICATIONS_PER_JOB and is dropped.
                    assert_eq!(
                        coord2.worker_mut().enqueue_sequenced_report(
                            crate::SequencedWorkerReport {
                                seq: crate::JobReportSeq::try_new(cap + 2).ok()?,
                                report: WorkerReport::LateNotification {
                                    job: j1,
                                    detail: "capped-drop".to_owned(),
                                },
                            }
                        ),
                        Ok(())
                    );
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                    let rec2 = Coordinator::try_recover_with_context_sink(
                        coord2.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(MockWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord2.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    )
                    .ok()?;
                    assert_eq!(
                        rec2.worker().orderer().next_expected_seq(j1),
                        crate::JobReportSeq::try_new(cap + 3).ok()
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[derive(Clone)]
            struct FailCursorStore {
                inner: InMemoryEventLogStore,
                fail_cursor: bool,
            }

            impl EventLogStore for FailCursorStore {
                fn load_snapshot(&self) -> Result<crate::EventLogSnapshot, StoreError> {
                    self.inner.load_snapshot()
                }
                fn persist_accepted(
                    &mut self,
                    event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    self.inner.persist_accepted(event)
                }
                fn persist_accepted_with_metadata(
                    &mut self,
                    event: &symbiote_event_log::Accepted<Fact>,
                    metadata: &crate::AcceptedReportMetadata,
                ) -> Result<(), StoreError> {
                    self.inner.persist_accepted_with_metadata(event, metadata)
                }
                fn accepted_report_metadata(
                    &self,
                    event_id: EventId,
                ) -> Option<crate::AcceptedReportMetadata> {
                    self.inner.accepted_report_metadata(event_id)
                }
                fn persist_rejected(
                    &mut self,
                    id: EventId,
                    reason: &str,
                ) -> Result<(), StoreError> {
                    self.inner.persist_rejected(id, reason)
                }
                fn persist_rejected_with_cursor(
                    &mut self,
                    id: EventId,
                    reason: &str,
                    cursor: Option<(JobId, crate::JobReportSeq)>,
                ) -> Result<(), StoreError> {
                    self.inner.persist_rejected_with_cursor(id, reason, cursor)
                }
                fn persist_job_report_cursor(
                    &mut self,
                    job: JobId,
                    next_expected: crate::JobReportSeq,
                ) -> Result<(), StoreError> {
                    if self.fail_cursor {
                        return Err(StoreError::Backend("cursor io".to_owned()));
                    }
                    self.inner.persist_job_report_cursor(job, next_expected)
                }
                fn job_report_cursors(
                    &self,
                ) -> std::collections::BTreeMap<JobId, crate::JobReportSeq> {
                    self.inner.job_report_cursors()
                }
            }

            type FailCursorCoord = Coordinator<
                String,
                FailCursorStore,
                InMemoryPatternCatalog<CapabilityId, GuardTag>,
                crate::OrderedWorkerPort<DurableMockWorker, String>,
                DeterministicEnv,
            >;

            fn setup_capped_late_notification_session() -> Option<FailCursorCoord> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::new(
                    FailCursorStore { inner: InMemoryEventLogStore::new(), fail_cursor: false },
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                coord
                    .start_session(SessionId::const_new::<86>(), wf, Context::empty(), tag)
                    .ok()?;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord
                    .worker_mut()
                    .enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
                    })
                    .ok()?;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cap = symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64;
                for s in 2u64..=(cap + 1) {
                    coord
                        .worker_mut()
                        .enqueue_sequenced_report(crate::SequencedWorkerReport {
                            seq: crate::JobReportSeq::try_new(s).ok()?,
                            report: WorkerReport::LateNotification {
                                job: j1,
                                detail: format!("late-{s}"),
                            },
                        })
                        .ok()?;
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                coord
                    .worker_mut()
                    .enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::try_new(cap + 2).ok()?,
                        report: WorkerReport::LateNotification {
                            job: j1,
                            detail: "capped-drop".to_owned(),
                        },
                    })
                    .ok()?;
                Some(coord)
            }

            #[test]
            fn propagates_cursor_persistence_errors_on_capped_drop_during_tick_recovery_and_sync() {
                let checked = (|| -> Option<()> {
                    let capped_seq = crate::JobReportSeq::try_new(
                        symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64 + 2,
                    )
                    .ok()?;
                    let coord = setup_capped_late_notification_session()?;
                    let mut unacked_worker = coord.worker().clone();
                    assert!(unacked_worker.poll_durable_report().is_some());

                    // 1. Recovery path propagates cursor persistence error and keeps report unacknowledged.
                    let mut failing_store = coord.store().clone();
                    failing_store.fail_cursor = true;
                    let Err((returned_w, rec_err)) = Coordinator::try_recover_with_context_sink(
                        failing_store.clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        unacked_worker.clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        return None;
                    };
                    assert!(matches!(rec_err, RuntimeError::Store(StoreError::Backend(_))));
                    assert_eq!(returned_w.unacknowledged_report_seq(), Some(capped_seq));

                    // 2. tick() capped-drop path propagates cursor persistence error without acknowledging.
                    let mut tick_coord = Coordinator::try_recover_with_context_sink(
                        failing_store.clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        coord.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    )
                    .ok()?;
                    assert!(matches!(
                        tick_coord.tick(),
                        Err(RuntimeError::Store(StoreError::Backend(_)))
                    ));
                    assert_eq!(tick_coord.worker().unacknowledged_report_seq(), Some(capped_seq));

                    // 3. sync_worker_after_mut path (via worker_mut() + tick()) propagates cursor error.
                    let mut sync_coord = Coordinator::try_recover_with_context_sink(
                        failing_store,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    )
                    .ok()?;
                    *sync_coord.worker_mut() = unacked_worker;
                    assert!(matches!(
                        sync_coord.tick(),
                        Err(RuntimeError::Store(StoreError::Backend(_)))
                    ));
                    assert_eq!(sync_coord.worker().unacknowledged_report_seq(), Some(capped_seq));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn swapped_ordered_worker_advances_cursor_when_buffered_report_commits() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<89>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // W1 holds unacknowledged Started(seq=1).
                    let mut w1 = coord.worker().clone();
                    w1.enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job: j1 },
                    })
                    .ok()?;
                    assert!(w1.poll_durable_report().is_some());

                    // W2 is a replacement ordered wrapper with Succeeded(seq=2) buffered ahead.
                    let mut w2 = coord.worker().clone();
                    w2.enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<2>(),
                        report: WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["ok".to_owned()],
                            expansion: None,
                        },
                    })
                    .ok()?;

                    let mut rec = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        w1,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    )
                    .ok()?;
                    *rec.worker_mut() = w2;

                    // Tick 1 commits W1's Started(1) and advances W2's cursor to 2, releasing seq=2.
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(rec.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    // Tick 2 commits W2's released Succeeded(2); Tick 3 completes.
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(rec.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        #[cfg(feature = "serde")]
        mod try_recover_with_durable_contexts {
            use std::path::PathBuf;
            use std::sync::Arc;
            use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

            use super::*;

            static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

            struct ScopedDir(PathBuf);

            impl ScopedDir {
                fn new(label: &str) -> Option<Self> {
                    let id = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                    let path = std::env::temp_dir().join(format!(
                        "symbiote-coord-durable-{label}-{}-{id}",
                        std::process::id()
                    ));
                    drop(std::fs::remove_dir_all(&path));
                    std::fs::create_dir_all(&path).ok()?;
                    Some(Self(path))
                }
            }

            impl Drop for ScopedDir {
                fn drop(&mut self) {
                    drop(std::fs::remove_dir_all(&self.0));
                }
            }

            struct DropSpyWorker {
                inner: DurableMockWorker,
                drops: Arc<AtomicUsize>,
            }

            impl Drop for DropSpyWorker {
                fn drop(&mut self) {
                    let _ = self.drops.fetch_add(1, Ordering::SeqCst);
                }
            }

            impl WorkerPort<String> for DropSpyWorker {
                fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                    self.inner.dispatch(job)
                }
                fn send_cancel(&mut self, job: JobId) {
                    self.inner.send_cancel(job);
                }
                fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_report()
                }
                fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_durable_report()
                }
                fn acknowledge_report(&mut self, job: JobId) {
                    self.inner.acknowledge_report(job);
                }
                fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                    self.inner.unacknowledged_report()
                }
                fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                    self.inner.job_ownership(job)
                }
                fn session_binding(&self) -> Option<crate::SessionBinding> {
                    self.inner.session_binding()
                }
                fn bind_session(
                    &mut self,
                    binding: crate::SessionBinding,
                ) -> Result<(), crate::WorkerSessionError> {
                    self.inner.bind_session(binding)
                }
            }

            fn start_durable_session(
                dir: &ScopedDir,
                session: SessionId,
                goal: &str,
            ) -> Option<(crate::SessionBinding, DurableMockWorker)> {
                let persistence = crate::SessionPersistence::open(&dir.0).ok()?;
                let ev_store = persistence.open_event_log().ok()?;
                let durable_ctx = persistence.open_durable_context_store::<String>().ok()?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::with_durable_contexts(
                    ev_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    durable_ctx,
                );
                let init = Context::try_new(vec![goal.to_owned()]).ok()?;
                drop(coord.start_session(session, wf, init, tag).ok()?);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let binding = coord.session_binding()?;
                let worker = coord.worker().clone();
                Some((binding, worker))
            }

            #[test]
            fn recovers_started_session_and_returns_foreign_worker_intact_on_mismatch() {
                let checked = (|| -> Option<()> {
                    let dir_a = ScopedDir::new("a")?;
                    let dir_b = ScopedDir::new("b")?;
                    let (binding_a, worker_a) =
                        start_durable_session(&dir_a, SessionId::const_new::<91>(), "goal-A")?;
                    let (binding_b, _worker_b) =
                        start_durable_session(&dir_b, SessionId::const_new::<92>(), "goal-B")?;

                    let drops = Arc::new(AtomicUsize::new(0));
                    let foreign = DropSpyWorker { inner: worker_a, drops: Arc::clone(&drops) };
                    let pers_b = crate::SessionPersistence::open(&dir_b.0).ok()?;
                    let mismatch = Coordinator::try_recover_with_durable_contexts(
                        pers_b.open_event_log().ok()?,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        foreign,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        pers_b.open_durable_context_store::<String>().ok()?,
                    );
                    let Err((returned_worker, err)) = mismatch else {
                        return None;
                    };
                    assert_eq!(
                        err,
                        RuntimeError::WorkerSessionMismatch {
                            expected: Some(binding_b),
                            actual: binding_a,
                        }
                    );
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    assert_eq!(returned_worker.session_binding(), Some(binding_a));

                    let pers_a = crate::SessionPersistence::open(&dir_a.0).ok()?;
                    let mut recovered_a = Coordinator::try_recover_with_durable_contexts(
                        pers_a.open_event_log().ok()?,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        returned_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        pers_a.open_durable_context_store::<String>().ok()?,
                    )
                    .ok()?;
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    assert_eq!(recovered_a.session_binding(), Some(binding_a));
                    let j1 = JobId::const_new::<1>();
                    recovered_a
                        .worker_mut()
                        .inner
                        .reports
                        .push_back(WorkerReport::Started { job: j1 });
                    recovered_a.worker_mut().inner.reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["done".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn returns_worker_intact_on_incomplete_context_recovery() {
                let checked = (|| -> Option<()> {
                    let dir_a = ScopedDir::new("incomplete-a")?;
                    let dir_empty = ScopedDir::new("incomplete-empty")?;
                    let (_binding_a, worker_a) =
                        start_durable_session(&dir_a, SessionId::const_new::<93>(), "goal-C")?;

                    let drops = Arc::new(AtomicUsize::new(0));
                    let spy = DropSpyWorker { inner: worker_a, drops: Arc::clone(&drops) };
                    let pers_a = crate::SessionPersistence::open(&dir_a.0).ok()?;
                    let pers_empty = crate::SessionPersistence::open(&dir_empty.0).ok()?;
                    let res = Coordinator::try_recover_with_durable_contexts(
                        pers_a.open_event_log().ok()?,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        spy,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        pers_empty.open_durable_context_store::<String>().ok()?,
                    );
                    let Err((_returned, err)) = res else {
                        return None;
                    };
                    assert!(matches!(err, RuntimeError::IncompleteContextRecovery(_)));
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod try_with_run_salt {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::*;

            struct DropSpyWorker {
                inner: DurableMockWorker,
                drops: Arc<AtomicUsize>,
            }

            impl Drop for DropSpyWorker {
                fn drop(&mut self) {
                    let _ = self.drops.fetch_add(1, Ordering::SeqCst);
                }
            }

            impl WorkerPort<String> for DropSpyWorker {
                fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                    self.inner.dispatch(job)
                }

                fn send_cancel(&mut self, job: JobId) {
                    self.inner.send_cancel(job);
                }

                fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_report()
                }

                fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_durable_report()
                }

                fn acknowledge_report(&mut self, job: JobId) {
                    self.inner.acknowledge_report(job);
                }

                fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                    self.inner.unacknowledged_report()
                }

                fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                    self.inner.job_ownership(job)
                }

                fn session_binding(&self) -> Option<SessionBinding> {
                    self.inner.session_binding()
                }

                fn retention_state(&self) -> crate::domain::WorkerRetentionState {
                    self.inner.retention_state()
                }

                fn bind_session(
                    &mut self,
                    binding: SessionBinding,
                ) -> Result<(), WorkerSessionError> {
                    self.inner.bind_session(binding)
                }
            }

            #[test]
            fn preserves_coordinator_and_worker_without_dropping_after_start() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let drops = Arc::new(AtomicUsize::new(0));
                    let spy = DropSpyWorker {
                        inner: DurableMockWorker::default(),
                        drops: Arc::clone(&drops),
                    };
                    let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
                    let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        spy,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    )
                    .try_with_run_salt(salt_1)
                    .ok()?;
                    assert_eq!(coord.run_salt(), Some(salt_1));
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<84>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .ok()?,
                    );
                    let Err((mut returned, err)) = coord.try_with_run_salt(salt_2) else {
                        return None;
                    };
                    assert_eq!(err, RuntimeError::Kernel(KernelError::SessionAlreadyStarted));
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    assert_eq!(returned.run_salt(), Some(salt_1));
                    // Coordinator remains usable after rejection.
                    assert!(matches!(returned.tick().ok()?, TickOutcome::Progressed(_)));
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    drop(returned);
                    assert_eq!(drops.load(Ordering::SeqCst), 1);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod with_run_salt {
            use super::*;

            fn start_salted_run(
                salt: Option<crate::domain::SessionRunSalt>,
            ) -> Option<DurableCoord> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let sid = SessionId::const_new::<1>();
                let base = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                let mut coord = match salt {
                    Some(s) => base.with_run_salt(s).ok()?,
                    None => base,
                };
                assert_eq!(coord.run_salt(), salt);
                drop(coord.start_session(sid, wf, Context::empty(), tag).ok()?);
                Some(coord)
            }

            #[test]
            fn disambiguates_identical_independent_runs() {
                let checked = (|| -> Option<()> {
                    let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
                    let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
                    let run_1 = start_salted_run(Some(salt_1))?;
                    let run_2 = start_salted_run(Some(salt_2))?;
                    let unsalted = start_salted_run(None)?;

                    let (b1, b2, b0) = (
                        run_1.session_binding()?,
                        run_2.session_binding()?,
                        unsalted.session_binding()?,
                    );
                    assert_ne!(b1, b2);
                    assert_ne!(b1, b0);
                    assert_ne!(b2, b0);

                    assert_eq!(
                        DurableCoord::verify_worker_binding(
                            run_2.store(),
                            run_2.contexts(),
                            run_1.worker(),
                        ),
                        Err(RuntimeError::WorkerSessionMismatch { expected: Some(b2), actual: b1 })
                    );
                    assert_eq!(
                        Coordinator::recover(
                            run_1.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            unsalted.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            run_1.contexts().clone(),
                        )
                        .err(),
                        Some(RuntimeError::WorkerSessionMismatch {
                            expected: Some(b1),
                            actual: b0,
                        })
                    );
                    assert_eq!(
                        Coordinator::recover(
                            unsalted.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            run_1.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            unsalted.contexts().clone(),
                        )
                        .err(),
                        Some(RuntimeError::WorkerSessionMismatch {
                            expected: Some(b0),
                            actual: b1,
                        })
                    );
                    assert_eq!(
                        DurableCoord::verify_worker_binding(
                            run_1.store(),
                            run_1.contexts(),
                            run_1.worker(),
                        ),
                        Ok(Some(b1))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_reconfiguration_after_start_and_recovery() {
                let checked = (|| -> Option<()> {
                    let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
                    let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
                    let run_1 = start_salted_run(Some(salt_1))?;
                    let b1 = run_1.session_binding()?;
                    let rec_1 = Coordinator::recover(
                        run_1.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        run_1.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        run_1.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec_1.run_salt(), Some(salt_1));
                    assert_eq!(rec_1.session_binding(), Some(b1));
                    assert_eq!(
                        rec_1.with_run_salt(salt_2).err(),
                        Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                    );
                    assert_eq!(
                        run_1.with_run_salt(salt_2).err(),
                        Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod run_salt {
            use super::*;

            #[test]
            fn reflects_configured_and_recovered_persisted_salt() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let sid = SessionId::const_new::<84>();
                    let salt = crate::domain::SessionRunSalt::const_new::<99>();

                    let unsalted = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    assert_eq!(unsalted.run_salt(), None);

                    let mut salted = unsalted.with_run_salt(salt).ok()?;
                    assert_eq!(salted.run_salt(), Some(salt));
                    drop(salted.start_session(sid, wf, Context::empty(), tag).ok()?);
                    assert_eq!(salted.run_salt(), Some(salt));

                    let recovered = Coordinator::recover(
                        salted.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        salted.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        salted.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(recovered.run_salt(), Some(salt));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod resolve_in_doubt_cancelled {
            use super::*;

            #[test]
            fn resolves_orphaned_cancelled_in_doubt_job_and_frees_capacity() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let mut before =
                        make_running_durable_session(SessionId::const_new::<85>(), "g")?;
                    assert_eq!(
                        before.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::WorkerStillOwnsJob(j1))
                    );
                    drop(before.request_cancel(j1).ok()?);
                    assert_eq!(
                        before.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::WorkerStillOwnsJob(j1))
                    );

                    // Recover with a fresh unowning worker -> tick marks j1 InDoubt.
                    let mut after = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(
                        after.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                            job: j1,
                            phase: JobPhase::Running,
                        }))
                    );
                    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(after.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                    assert_eq!(after.view().job(j1).map(|r| r.cancel_requested), Some(true));
                    assert_eq!(after.view().admission_count(), 1);
                    assert_eq!(
                        after.resolve_in_doubt_cancelled(JobId::const_new::<99>()),
                        Err(RuntimeError::Kernel(
                            KernelError::UnknownJob(JobId::const_new::<99>())
                        ))
                    );

                    // Pending unacknowledged report blocks resolve_in_doubt_cancelled.
                    after.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(
                        after.worker_mut().poll_durable_report(),
                        Some(WorkerReport::Started { job: j1 })
                    );
                    assert_eq!(
                        after.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                    // Now resolve_in_doubt_cancelled terminates j1 as Cancelled and frees capacity.
                    let cancelled = after.resolve_in_doubt_cancelled(j1).ok()?;
                    assert!(matches!(
                        cancelled.payload(),
                        Fact::JobCancelled { job, .. } if *job == j1
                    ));
                    assert_eq!(after.view().job(j1).map(|r| r.phase), Some(JobPhase::Cancelled));
                    assert_eq!(after.view().admission_count(), 0);
                    assert_eq!(
                        after.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                            job: j1,
                            phase: JobPhase::Cancelled,
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_uncancelled_in_doubt_job_with_cancel_not_requested() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut uncancelled = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        uncancelled
                            .start_session(SessionId::const_new::<86>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(uncancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(uncancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let mut uncancelled_rec = Coordinator::recover(
                        uncancelled.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        uncancelled.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(uncancelled_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        uncancelled_rec.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::Kernel(KernelError::CancelNotRequested(j1)))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        #[test]
        fn start_session_rejects_fresh_coordinator_on_non_empty_store() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;

                let mut first = make_coordinator(1);
                drop(
                    first
                        .start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag)
                        .ok()?,
                );
                let existing_store = first.store().clone();
                let existing_contexts = first.contexts().clone();

                // A fresh coordinator paired with a non-empty store must fail closed repeatedly
                // without interning contexts, advancing EventIds, or writing a second session.
                let mut fresh = Coordinator::new(
                    existing_store.clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                for _ in 0..3 {
                    assert_eq!(
                        fresh.start_session(
                            SessionId::const_new::<2>(),
                            wf.clone(),
                            seed.clone(),
                            tag,
                        ),
                        Err(RuntimeError::StoreNotEmpty)
                    );
                    assert!(fresh.contexts().is_empty());
                    assert_eq!(fresh.store().accepted().len(), 1);
                }

                // Recovering the same store succeeds and preserves Session 1.
                let recovered = Coordinator::recover(
                    existing_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    existing_contexts,
                );
                assert_eq!(
                    recovered.ok().and_then(|c| c.view().session_id()),
                    Some(SessionId::const_new::<1>())
                );

                // A rejected-only store is also rejected for fresh start_session, while recover allows starting.
                let mut rej_only_store = InMemoryEventLogStore::new();
                rej_only_store.persist_rejected(EventId::try_new(1, 1).ok()?, "prior").ok()?;
                let mut fresh_rej = Coordinator::new(
                    rej_only_store.clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    fresh_rej.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        seed.clone(),
                        tag
                    ),
                    Err(RuntimeError::StoreNotEmpty)
                );

                let mut recovered_rej = Coordinator::recover(
                    rej_only_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                )
                .ok()?;
                let started =
                    recovered_rej.start_session(SessionId::const_new::<1>(), wf, seed, tag).ok()?;
                assert_eq!(started.id(), EventId::try_new(1, 2).ok()?);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn record_too_large_on_context_sink_retires_succeeded_without_wedging() {
            struct SizeLimitedContextSink {
                max_item_bytes: usize,
            }

            impl crate::event_store::ContextStoreSink<String> for SizeLimitedContextSink {
                fn persist_context(
                    &mut self,
                    _id: symbiote_context::ContextId,
                    context: &Context<String>,
                ) -> Result<(), StoreError> {
                    let total: usize = context.items().iter().map(String::len).sum();
                    if total > self.max_item_bytes {
                        return Err(StoreError::RecordTooLarge {
                            actual: total,
                            limit: self.max_item_bytes,
                        });
                    }
                    Ok(())
                }
            }

            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                let mut ctx_coord = Coordinator::with_context_sink(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                    SizeLimitedContextSink { max_item_bytes: 16 },
                );
                drop(
                    ctx_coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                ctx_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                ctx_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["this-context-exceeds-16-bytes".to_owned()],
                    expansion: None,
                });
                let ctx_failed = ctx_coord.tick().ok()?;
                assert!(matches!(
                    ctx_failed,
                    TickOutcome::Progressed(ref acc)
                        if matches!(
                            acc.payload(),
                            Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                                if *job == j1
                        )
                ));
                assert_eq!(ctx_coord.view().admission_count(), 0);
                assert_eq!(ctx_coord.tick(), Ok(TickOutcome::Idle));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        struct SelectiveTooLargeStore {
            inner: InMemoryEventLogStore,
            fail_accepted_success: bool,
            fail_rejected: bool,
        }

        impl EventLogStore for SelectiveTooLargeStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                self.inner.load_snapshot()
            }

            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                if self.fail_accepted_success
                    && matches!(event.payload(), Fact::JobSucceeded { .. })
                {
                    return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
                }
                self.inner.persist_accepted(event)
            }

            fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
                if self.fail_rejected {
                    return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
                }
                self.inner.persist_rejected(id, reason)
            }
        }

        #[test]
        fn record_too_large_fallback_reuses_event_id_and_restricts_to_accepted_success() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                // 1. Accepted JobSucceeded RecordTooLarge falls back reusing the exact uncommitted EventId (2:2).
                let mut coord = Coordinator::new(
                    SelectiveTooLargeStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_accepted_success: true,
                        fail_rejected: false,
                    },
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                let started = coord.tick().ok()?;
                assert!(
                    matches!(started, TickOutcome::Progressed(ref acc) if acc.id() == EventId::try_new(2, 1).ok()?)
                );
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["huge".to_owned()],
                    expansion: None,
                });
                let fallback = coord.tick().ok()?;
                assert!(matches!(
                    fallback,
                    TickOutcome::Progressed(ref acc)
                        if acc.id() == EventId::try_new(2, 2).ok()?
                            && matches!(
                                acc.payload(),
                                Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                                    if *job == j1
                            )
                ));

                // 2. Refused ReportSuccess hitting RecordTooLarge on persist_rejected must NOT kill a Submitted job.
                let mut ref_coord = Coordinator::new(
                    SelectiveTooLargeStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_accepted_success: false,
                        fail_rejected: true,
                    },
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    ref_coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(ref_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(ref_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                ref_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["premature".to_owned()],
                    expansion: None,
                });
                assert!(matches!(
                    ref_coord.tick(),
                    Err(RuntimeError::Store(StoreError::RecordTooLarge { .. }))
                ));
                assert_eq!(ref_coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Submitted));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        struct InvalidContextSink;

        impl crate::event_store::ContextStoreSink<String> for InvalidContextSink {
            fn persist_context(
                &mut self,
                _id: symbiote_context::ContextId,
                context: &Context<String>,
            ) -> Result<(), StoreError> {
                if context.items().len() >= 4 {
                    return Err(StoreError::InvalidRecord("non-round-trippable".to_owned()));
                }
                Ok(())
            }
        }

        #[test]
        fn composite_entry_retires_cleanly_on_invalid_record_without_wedging() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let child = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let t3 = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let t4 = Transition::try_composite(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p6],
                    child,
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()?,
                    p1,
                    p6,
                    Vec::new(),
                )
                .ok()?;

                let mut coord = Coordinator::with_context_sink(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                    InvalidContextSink,
                );
                let init = Context::try_new(vec!["root".to_owned()]).ok()?;
                drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
                let mut saw_invalid_rejection = false;
                for _ in 0..32 {
                    match coord.tick().ok()? {
                        TickOutcome::Progressed(acc) => {
                            if let Fact::JobSubmitted { job, .. } = acc.payload() {
                                let delta = format!("d-{}", job.as_u64());
                                coord
                                    .worker_mut()
                                    .reports
                                    .push_back(WorkerReport::Started { job: *job });
                                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                    job: *job,
                                    outcome: tag,
                                    context_delta: vec![delta],
                                    expansion: None,
                                });
                            } else if matches!(
                                acc.payload(),
                                Fact::CompositeEntryRejected {
                                    reason: CompositeEntryRejectionReason::InvalidRecord,
                                    ..
                                }
                            ) {
                                saw_invalid_rejection = true;
                            }
                        }
                        TickOutcome::Idle => break,
                        _ => {}
                    }
                }
                assert!(saw_invalid_rejection);
                assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Clone)]
        struct FloodDurableWorker {
            session: WorkerSessionSlot,
            reports: VecDeque<WorkerReport<String>>,
            unacked: Option<WorkerReport<String>>,
            acked: usize,
        }

        impl FloodDurableWorker {
            fn new() -> Self {
                Self {
                    session: WorkerSessionSlot::new(),
                    reports: VecDeque::new(),
                    unacked: None,
                    acked: 0,
                }
            }
        }

        impl WorkerPort<String> for FloodDurableWorker {
            fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.unacked.take().or_else(|| self.reports.pop_front())
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                if let Some(report) = self.unacked.as_ref() {
                    return Some(report.clone());
                }
                let next = self.reports.pop_front()?;
                self.unacked = Some(next.clone());
                Some(next)
            }

            fn acknowledge_report(&mut self, job: JobId) {
                if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                    self.unacked = None;
                    self.acked += 1;
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                self.unacked.clone()
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                self.session.binding()
            }

            fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
                self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
            }
        }

        pub(in crate::coordinator) mod tick {
            use super::*;

            #[test]
            fn record_too_large_on_succeeded_fact_retires_cleanly_across_transient_fallback_fault()
            {
                struct SizeLimitedStore {
                    inner: InMemoryEventLogStore,
                    fail_next_failure_persist: bool,
                }

                impl EventLogStore for SizeLimitedStore {
                    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                        self.inner.load_snapshot()
                    }

                    fn persist_accepted(
                        &mut self,
                        event: &symbiote_event_log::Accepted<Fact>,
                    ) -> Result<(), StoreError> {
                        if matches!(event.payload(), Fact::JobSucceeded { .. }) {
                            return Err(StoreError::RecordTooLarge {
                                actual: 5_000_000,
                                limit: 4_194_304,
                            });
                        }
                        if self.fail_next_failure_persist
                            && matches!(event.payload(), Fact::JobFailed { .. })
                        {
                            self.fail_next_failure_persist = false;
                            return Err(StoreError::Backend("transient io on fallback".to_owned()));
                        }
                        self.inner.persist_accepted(event)
                    }

                    fn persist_rejected(
                        &mut self,
                        id: EventId,
                        reason: &str,
                    ) -> Result<(), StoreError> {
                        self.inner.persist_rejected(id, reason)
                    }
                }

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        SizeLimitedStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next_failure_persist: true,
                        },
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(
                        coord.tick(),
                        Err(RuntimeError::Store(StoreError::Backend(
                            "transient io on fallback".to_owned()
                        )))
                    );
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    let fallback = coord.tick().ok()?;
                    assert!(matches!(
                        fallback,
                        TickOutcome::Progressed(ref acc)
                            if acc.id() == EventId::try_new(2, 2).ok()?
                                && matches!(
                                    acc.payload(),
                                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                                        if *job == j1
                                )
                    ));
                    assert_eq!(coord.view().admission_count(), 0);
                    assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn transient_fallback_retry_preserves_uncommitted_event_id_at_final_local_seq() {
                struct TransientFallbackStore {
                    inner: InMemoryEventLogStore,
                    fail_next_failure: bool,
                }

                impl EventLogStore for TransientFallbackStore {
                    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                        self.inner.load_snapshot()
                    }

                    fn persist_accepted(
                        &mut self,
                        event: &symbiote_event_log::Accepted<Fact>,
                    ) -> Result<(), StoreError> {
                        if matches!(event.payload(), Fact::JobSucceeded { .. }) {
                            return Err(StoreError::RecordTooLarge {
                                actual: 5_000_000,
                                limit: 4_194_304,
                            });
                        }
                        if self.fail_next_failure
                            && matches!(event.payload(), Fact::JobFailed { .. })
                        {
                            self.fail_next_failure = false;
                            return Err(StoreError::Backend("transient io on fallback".to_owned()));
                        }
                        self.inner.persist_accepted(event)
                    }

                    fn persist_rejected(
                        &mut self,
                        id: EventId,
                        reason: &str,
                    ) -> Result<(), StoreError> {
                        self.inner.persist_rejected(id, reason)
                    }
                }

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut max_env = DeterministicEnv::new();
                    max_env.set_producer_next_seq(
                        WORKER_PRODUCER,
                        symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_806>(),
                    );
                    let mut coord = Coordinator::new(
                        TransientFallbackStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next_failure: true,
                        },
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        max_env,
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(
                        coord.tick(),
                        Err(RuntimeError::Store(StoreError::Backend(
                            "transient io on fallback".to_owned()
                        )))
                    );
                    let final_fallback = coord.tick().ok()?;
                    assert!(matches!(
                        final_fallback,
                        TickOutcome::Progressed(ref acc)
                            if acc.id() == EventId::try_new(2, 9_223_372_036_854_775_807).ok()?
                                && matches!(
                                    acc.payload(),
                                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                                        if *job == j1
                                )
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[derive(Default, Clone)]
            struct TokenCancelWorker {
                inner: DurableMockWorker,
                cancel_tokens: Vec<(JobId, EventId)>,
            }

            impl WorkerPort<String> for TokenCancelWorker {
                fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                    self.inner.dispatch(job)
                }

                fn send_cancel(&mut self, job: JobId) {
                    self.inner.send_cancel(job);
                }

                fn send_cancel_with_token(&mut self, job: JobId, cancel_event: EventId) {
                    self.cancel_tokens.push((job, cancel_event));
                    self.inner.send_cancel(job);
                }

                fn requires_cancel_token(&self) -> bool {
                    true
                }

                fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_report()
                }

                fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                    self.inner.poll_durable_report()
                }

                fn acknowledge_report(&mut self, job: JobId) {
                    self.inner.acknowledge_report(job);
                }

                fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                    self.inner.unacknowledged_report()
                }

                fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                    self.inner.job_ownership(job)
                }

                fn session_binding(&self) -> Option<SessionBinding> {
                    self.inner.session_binding()
                }

                fn retention_state(&self) -> crate::domain::WorkerRetentionState {
                    self.inner.retention_state()
                }

                fn bind_session(
                    &mut self,
                    binding: SessionBinding,
                ) -> Result<(), WorkerSessionError> {
                    self.inner.bind_session(binding)
                }
            }

            #[test]
            fn rejects_mismatched_and_uncorrelated_cancel_acks_without_wedging_job() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        TokenCancelWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<87>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().inner.reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let cancel_ev = coord.request_cancel(j1).ok()?.id();
                    assert_eq!(coord.worker().cancel_tokens, vec![(j1, cancel_ev)]);

                    // 1. Bare uncorrelated CancelAcknowledged is refused and does NOT wedge j1.
                    coord
                        .worker_mut()
                        .inner
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    // 2. Wrong cancel_event token is refused with CancelRequestMismatch.
                    let wrong_ev = EventId::try_new(1, 1).ok()?;
                    coord.worker_mut().inner.reports.push_back(
                        WorkerReport::CancelAcknowledgedWithToken {
                            job: j1,
                            cancel_event: wrong_ev,
                        },
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    // 3. Matching token transitions Running -> CancelObserved, and recovery
                    //    reconciles an unacknowledged matching token idempotently while
                    //    redelivering the exact cancel_event token.
                    let matching = WorkerReport::CancelAcknowledgedWithToken {
                        job: j1,
                        cancel_event: cancel_ev,
                    };
                    coord.worker_mut().inner.reports.push_back(matching.clone());
                    let mut w_unacked = coord.worker().clone();
                    assert_eq!(w_unacked.poll_durable_report(), Some(matching));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::CancelObserved)
                    );

                    w_unacked.cancel_tokens.clear();
                    let rec = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w_unacked,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(rec.worker().unacknowledged_report(), None);
                    assert_eq!(rec.worker().cancel_tokens, vec![(j1, cancel_ev)]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn capped_late_notifications_drop_in_bounded_batches_while_premature_still_refuses() {
                use symbiote_kernel::{LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB};

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let j1 = JobId::const_new::<1>();
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Premature late notification on a Running job still refuses cleanly.
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: j1,
                        detail: "too early".to_owned(),
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    // Unknown job late notification still refuses cleanly.
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: JobId::const_new::<99>(),
                        detail: "unknown".to_owned(),
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    let rejected_before_flood = coord.view().event_log().rejected().len();
                    assert_eq!(rejected_before_flood, 2);

                    // Transition j1 to Failed.
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::CapabilityError,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Push cap + MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 5 notifications.
                    let excess = MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 5;
                    let cap = MAX_LATE_NOTIFICATIONS_PER_JOB;
                    for idx in 0..(cap + excess) {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j1,
                            detail: format!("late-{idx}"),
                        });
                    }

                    for _ in 0..cap {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    assert_eq!(
                        coord.view().late_notification_count(j1),
                        Some(LateNotificationCount::MAX)
                    );
                    let accepted_at_cap = coord.view().event_log().accepted().len();

                    // One tick drops exactly MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK and yields Idle.
                    let acked_before_drop = coord.worker().acked;
                    assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                    assert_eq!(
                        coord.worker().acked - acked_before_drop,
                        MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK
                    );
                    assert_eq!(coord.worker().reports.len(), 5);
                    assert_eq!(coord.view().event_log().accepted().len(), accepted_at_cap);
                    assert_eq!(coord.view().event_log().rejected().len(), rejected_before_flood);

                    // Next tick drains the remaining 5 capped notifications cleanly.
                    assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                    assert_eq!(coord.worker().reports.len(), 0);
                    assert_eq!(coord.worker().unacked, None);

                    // Recovery with a lingering unacknowledged capped LateNotification acknowledges it.
                    let mut rec_worker = FloodDurableWorker::new();
                    rec_worker.session = coord.worker().session;
                    rec_worker.unacked = Some(WorkerReport::LateNotification {
                        job: j1,
                        detail: "recovered-excess".to_owned(),
                    });
                    let mut recovered = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        rec_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(recovered.tick(), Ok(TickOutcome::Idle));
                    assert_eq!(recovered.worker().unacked, None);
                    assert_eq!(recovered.view().event_log().accepted().len(), accepted_at_cap);
                    assert_eq!(
                        recovered.view().event_log().rejected().len(),
                        rejected_before_flood
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn session_wide_late_notification_cap_drops_excess_across_jobs_without_log_growth() {
                use symbiote_kernel::{
                    MAX_LATE_NOTIFICATIONS_PER_JOB, SessionLateNotificationCount,
                };

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<414>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    // Create 9 retired jobs via InDoubt -> RetryEvidence -> RetryJob.
                    let mut current = JobId::const_new::<1>();
                    let mut retired = Vec::new();
                    for step in 1u64..=9 {
                        if step == 1 {
                            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        drop(coord.mark_in_doubt(current).ok()?);
                        let ev = RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::try_new(step).ok()?,
                        );
                        let ev_id = coord.record_retry_evidence(current, ev).ok()?.id();
                        drop(coord.retry_job(current, ev_id).ok()?);
                        retired.push(current);
                        current = JobId::try_new(step + 1).ok()?;
                    }
                    // Fill the session-wide cap (8 * 64 = 512) across the first 8 retired jobs.
                    for &job in &retired[..8] {
                        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                                job,
                                detail: format!("late-{idx}"),
                            });
                        }
                        for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                    }
                    assert_eq!(
                        coord.view().session_late_notification_count(),
                        SessionLateNotificationCount::MAX
                    );
                    let accepted_at_cap = coord.view().event_log().accepted().len();
                    let rejected_at_cap = coord.view().event_log().rejected().len();

                    // 9th retired job has 0 per-job late notifications, yet Coordinator drops them
                    // cleanly without writing to accepted or rejected EventLog entries!
                    assert_eq!(
                        coord.view().late_notification_count(retired[8]),
                        Some(symbiote_kernel::LateNotificationCount::ZERO)
                    );
                    for idx in 0..5 {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: retired[8],
                            detail: format!("session-capped-{idx}"),
                        });
                    }
                    let acked_before = coord.worker().acked;
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.worker().acked - acked_before, 5);
                    assert_eq!(coord.view().event_log().accepted().len(), accepted_at_cap + 1);
                    assert_eq!(coord.view().event_log().rejected().len(), rejected_at_cap);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn drop_budget_exhaustion_with_schedulable_created_job_returns_resumable_blocked() {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<415>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    // Retire j1 via InDoubt -> RetryEvidence -> RetryJob, leaving j2 in Created.
                    let j1 = JobId::const_new::<1>();
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(coord.mark_in_doubt(j1).ok()?);
                    let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                    let ev_id = coord.record_retry_evidence(j1, ev).ok()?.id();
                    drop(coord.retry_job(j1, ev_id).ok()?);
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j1,
                            detail: format!("fill-{idx}"),
                        });
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }

                    // Queue exactly MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK excess notifications
                    // while replacement j2 is admissible in Created.
                    for idx in 0..MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j1,
                            detail: format!("flood-{idx}"),
                        });
                    }
                    let acked_before = coord.worker().acked;
                    let first = coord.tick().ok()?;
                    assert!(
                        matches!(first, TickOutcome::Blocked(counts) if counts.queued().as_usize() == 1),
                        "expected resumable Blocked with queued replacement job, got {first:?}"
                    );
                    assert_eq!(
                        coord.worker().acked - acked_before,
                        MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK
                    );
                    // Subsequent tick submits replacement j2 cleanly.
                    let second = coord.tick().ok()?;
                    assert_eq!(second.kind(), TickKind::Progressed);
                    assert_eq!(
                        coord.view().job(JobId::const_new::<2>()).map(|r| r.phase),
                        Some(JobPhase::Submitted)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn excess_retry_evidence_drops_bounded_without_exhausting_rejected_capacity() {
                use symbiote_kernel::{MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::with_rejected_limits(1, 1024),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<416>(),
                                wf.clone(),
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Queue 18 distinct typed RetryEvidence reports followed by a healthy Reconciled.
                    for idx in 1u64..=18 {
                        let evidence = RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::try_new(idx).ok()?,
                        );
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
                    }
                    coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });

                    for _ in 0..MAX_RETRY_EVIDENCE_PER_JOB {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    assert_eq!(
                        coord.view().retry_evidence_count(j1),
                        Some(RetryEvidenceCount::MAX)
                    );

                    // Next tick drops excess reports 17 and 18 under the drop budget without consuming
                    // the single rejected slot, and processes the healthy Reconciled report cleanly.
                    let acked_before = coord.worker().acked;
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    assert_eq!(coord.worker().acked - acked_before, 3);
                    assert_eq!(coord.view().event_log().rejected().len(), 0);

                    // Also verify excess RetryEvidence on a cancel_requested InDoubt job drops cleanly.
                    let mut cancelled = Coordinator::new(
                        InMemoryEventLogStore::with_rejected_limits(1, 1024),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        cancelled
                            .start_session(SessionId::const_new::<417>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(cancelled.request_cancel(j1).ok()?);
                    cancelled.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                    assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    for idx in 1u64..=3 {
                        let evidence = RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::try_new(idx).ok()?,
                        );
                        cancelled
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
                    }
                    assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                    assert_eq!(cancelled.view().event_log().rejected().len(), 0);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn reconcile_capped_late_notification_counts_toward_per_tick_drop_cap() {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::CapabilityError,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j1,
                            detail: format!("fill-{idx}"),
                        });
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }

                    // 1 unacknowledged capped notification + 1,024 queued must drop only 1,024 total.
                    {
                        let w = coord.worker_mut();
                        w.unacked = Some(WorkerReport::LateNotification {
                            job: j1,
                            detail: "reconcile-1".to_owned(),
                        });
                        for idx in 0..MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                            w.reports.push_back(WorkerReport::LateNotification {
                                job: j1,
                                detail: format!("queued-{idx}"),
                            });
                        }
                    }
                    let acked_before = coord.worker().acked;
                    assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                    assert_eq!(
                        coord.worker().acked - acked_before,
                        MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK
                    );
                    assert_eq!(coord.worker().reports.len(), 1);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            pub(in crate::coordinator) fn make_flood_split_wf()
            -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let (p_in, p_a, p_b, p_out, p_term) = (
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                );
                let t_split = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p_in, None)],
                    vec![p_a, p_b],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t_main = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p_a, None)],
                    vec![p_out],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let t_side = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p_b, None)],
                    vec![p_term],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let net = PetriNet::try_new(
                    vec![p_in, p_a, p_b, p_out, p_term],
                    vec![t_split, t_main, t_side],
                )
                .ok()?;
                WorkflowNet::try_new(net, p_in, p_out, vec![p_term]).ok()
            }

            #[test]
            fn buffered_cancel_ack_committed_after_worker_replacement_reconciles_orphan() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<142>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(coord.request_cancel(j1).ok()?);
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    // Fail persistence of CancelAcknowledged once so it stays in pending_report.
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    // Replace worker with an empty same-session worker, restore store, then tick.
                    let binding = coord.session_binding()?;
                    let mut empty_worker = DurableMockWorker::default();
                    assert_eq!(empty_worker.bind_session(binding), Ok(()));
                    *coord.worker_mut() = empty_worker;
                    coord.store_mut().fail_accept = false;

                    // Tick 1 commits buffered CancelAcknowledged -> CancelObserved and registers orphan.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::CancelObserved)
                    );
                    // Tick 2 (without another worker_mut) reconciles unowned orphan to Cancelled.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Cancelled));
                    assert_eq!(coord.view().admission_count(), 0);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn buffered_reconciled_committed_after_worker_swap_reconciles_unowned_running_job() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<88>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));

                    let mut w1 = coord.worker().clone();
                    w1.unacked = Some(WorkerReport::Reconciled { job: j1 });
                    let w2 = DurableMockWorker::default();
                    assert_eq!(w2.job_ownership(j1), WorkerJobOwnership::Unknown);
                    let mut rec = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        w1,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    )
                    .ok()?;
                    *rec.worker_mut() = w2;

                    // Tick 1 commits buffered Reconciled -> Running and registers j1 as recovered.
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(rec.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    // Tick 2 detects w2 does not own j1 and reconciles Running -> InDoubt.
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(rec.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn drop_budget_exhaustion_reports_completed_when_session_already_completed() {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let (j1, j2, j3) =
                        (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
                    let mut coord = make_coordinator(4);
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<91>(),
                                make_flood_split_wf()?,
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    // Create + submit + finish split job j1.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["split".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Create + submit main (j2) and side (j3).
                    for _ in 0..4 {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    // Fail side job j3 and saturate its late-notification cap.
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut });
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("cap-{idx}"),
                        });
                    }
                    // Complete main job j2 so root exits and all scopes drain.
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j2,
                        outcome: tag,
                        context_delta: vec!["main-ok".to_owned()],
                        expansion: None,
                    });
                    for _ in 0..(4 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    assert!(coord.view().is_root_exited());
                    assert!(coord.view().is_all_scopes_drained());

                    // Flood exactly MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK excess notifications.
                    for idx in 0..MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("flood-{idx}"),
                        });
                    }
                    let outcome = coord.tick().ok()?;
                    assert_eq!(outcome.kind(), TickKind::Completed);
                    assert_eq!(outcome, TickOutcome::Completed(coord.view().root_exit_tokens()));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn finished_session_late_notification_flood_drains_without_idle() {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let (j1, j2, j3) =
                        (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
                    let mut coord = make_coordinator(4);
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<93>(),
                                make_flood_split_wf()?,
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["split".to_owned()],
                        expansion: None,
                    });
                    for _ in 0..6 {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut });
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("cap-{idx}"),
                        });
                    }
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j2,
                        outcome: tag,
                        context_delta: vec!["main-ok".to_owned()],
                        expansion: None,
                    });
                    for _ in 0..(4 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    assert!(coord.view().is_root_exited());
                    assert!(coord.view().is_all_scopes_drained());

                    let accepted_before = coord.store().accepted().len();
                    let rejected_before = coord.store().load_snapshot().ok()?.rejected.len();
                    let expected_tokens = coord.view().root_exit_tokens();
                    let flood_count = 2 * MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 100;
                    assert!(flood_count > 2_000);
                    for idx in 0..flood_count {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("flood-{idx}"),
                        });
                    }

                    let mut ticks = 0usize;
                    let mut idle_outcomes = 0usize;
                    while !coord.worker().reports.is_empty() {
                        let outcome = coord.tick().ok()?;
                        ticks += 1;
                        if outcome == TickOutcome::Idle {
                            idle_outcomes += 1;
                        }
                        assert_eq!(outcome, TickOutcome::Completed(expected_tokens.clone()));
                    }
                    assert_eq!(ticks, 3);
                    assert_eq!(idle_outcomes, 0);
                    assert_eq!(coord.tick(), Ok(TickOutcome::Completed(expected_tokens)));
                    assert_eq!(coord.store().accepted().len(), accepted_before);
                    assert_eq!(coord.store().load_snapshot().ok()?.rejected.len(), rejected_before);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn flood_drop_ceiling_does_not_mark_recovered_running_job_in_doubt() {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let (j1, j2, j3) =
                        (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
                    let mut before = make_coordinator(4);
                    drop(
                        before
                            .start_session(
                                SessionId::const_new::<90>(),
                                make_flood_split_wf()?,
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    for _ in 0..2 {
                        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    });
                    for _ in 0..6 {
                        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    before.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                    before.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                    before.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j3,
                        reason: FailureKind::CapabilityError,
                    });
                    for _ in 0..3 {
                        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        before.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("fill-{idx}"),
                        });
                        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }

                    let mut flood_worker = MockWorker::default();
                    for idx in 0..(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 20) {
                        flood_worker.reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("flood-{idx}"),
                        });
                    }
                    flood_worker.reports.push_back(WorkerReport::Succeeded {
                        job: j2,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: None,
                    });

                    let mut recovered = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::new(),
                        flood_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;

                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                    assert_eq!(recovered.view().job(j2).map(|r| r.phase), Some(JobPhase::Running));
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        recovered.view().job(j2).map(|r| r.phase),
                        Some(JobPhase::Succeeded)
                    );
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn refused_worker_report_at_rejected_cap_fails_closed_without_acknowledging() {
                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();

                    // Capacity 4 accepted AND 4 rejected: after StartSession + CreateJob + SubmitJob
                    // (3 accepted), 4 refused reports fill max_rejected while accepted still has room.
                    let mut coord = Coordinator {
                        persisted: super::super::super::PersistedState::with_max_events(
                            InMemoryEventLogStore::new(),
                            4,
                        ),
                        catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        worker: FloodDurableWorker::new(),
                        env: DeterministicEnv::new(),
                        policy: SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        contexts: ContextStore::<String>::new(),
                        context_sink: super::super::super::NoopContextSink,
                        pending_report: None,
                        pending_dispatch_failure: None,
                        recovered_jobs: BTreeSet::new(),
                        session_binding: None,
                        run_salt: None,
                        needs_cancel_redelivery: false,
                        persisted_report_metadata: BTreeMap::new(),
                    };
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().event_log().len(), 3);

                    let invalid = WorkerReport::Reconciled { job: j1 };
                    for _ in 0..4 {
                        coord.worker_mut().reports.push_back(invalid.clone());
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    }
                    assert_eq!(coord.view().event_log().rejected().len(), 4);
                    let acked_at_cap = coord.worker().acked;

                    // 5th invalid report hits Refusal::CapacityExceeded: must NOT acknowledge report.
                    coord.worker_mut().reports.push_back(invalid.clone());
                    assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
                    assert_eq!(coord.worker().acked, acked_at_cap);
                    assert_eq!(coord.worker().unacked, Some(invalid));
                    assert!(coord.pending_report.is_some());
                    assert_eq!(coord.view().event_log().rejected().len(), 4);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn worker_replacement_preserves_distinct_unacknowledged_success_report() {
                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let j1 = JobId::const_new::<1>();

                    // 1. Durable recovery with old snapshot retaining Started(1), swapped for a
                    //    newer snapshot retaining Succeeded(1) before ticking.
                    let mut before = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        FloodDurableWorker::new(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        before
                            .start_session(SessionId::const_new::<91>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(before.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    let mut old_snap = FloodDurableWorker::new();
                    old_snap.session = before.worker().session;
                    old_snap.unacked = Some(WorkerReport::CancelAcknowledged { job: j1 });

                    let mut newer_snap = FloodDurableWorker::new();
                    newer_snap.session = before.worker().session;
                    newer_snap.unacked = Some(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["fresh-ok".to_owned()],
                        expansion: None,
                    });

                    let mut recovered = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::new(),
                        old_snap,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;

                    *recovered.worker_mut() = newer_snap.clone();
                    // Tick 1 flushes old_snap's preserved unresolved CancelAcknowledged (refused)
                    // without acknowledging newer_snap's distinct Succeeded report.
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert!(recovered.worker().unacked.is_some());
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        recovered.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Succeeded)
                    );
                    assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                    // 2. Non-durable pending_report (Started(1)) refused after swapping in a durable
                    //    worker retaining Succeeded(1) must NOT acknowledge Succeeded(1).
                    let mut recovered2 = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::new(),
                        newer_snap,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()?;
                    recovered2.pending_report =
                        Some(super::super::super::PendingWorkerReport::new(
                            WorkerReport::Started { job: j1 },
                            None,
                        ));

                    assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert!(recovered2.worker().unacked.is_some());
                    assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        recovered2.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::Succeeded)
                    );
                    assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn worker_replacement_preserves_unpersisted_pending_success_across_cancel_and_direct_commands()
             {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    let mut coord = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    coord
                        .start_session(SessionId::const_new::<92>(), wf, Context::empty(), tag)
                        .ok()?;
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    // Request cancellation, then deliver Succeeded before cancel ack and fail persist.
                    coord.request_cancel(j1).ok()?;
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["won-race".to_owned()],
                        expansion: None,
                    });
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    assert!(coord.pending_report.is_some());

                    // Restore store availability and swap in an empty DurableMockWorker.
                    coord.store_mut().fail_accept = false;
                    let replacement = DurableMockWorker {
                        session: coord.worker().session,
                        ..DurableMockWorker::default()
                    };
                    *coord.worker_mut() = replacement;

                    // Direct commands must still fail closed with PendingWorkerReport instead of
                    // allowing mark_in_doubt / resolve_in_doubt_cancelled to discard the buffered success.
                    assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                    assert_eq!(
                        coord.resolve_in_doubt_cancelled(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );

                    // Next tick must persist the buffered Succeeded report and complete the Session.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[derive(Debug, Clone, PartialEq, Eq, Hash)]
            pub(in crate::coordinator) struct SizedBytesItem {
                pub(in crate::coordinator) tag: u32,
                pub(in crate::coordinator) bytes: usize,
            }

            impl symbiote_context::ContextItemBytes for SizedBytesItem {
                fn context_item_bytes(&self) -> usize {
                    self.bytes
                }
            }

            #[derive(Debug, Default)]
            pub(in crate::coordinator) struct SizedBytesWorker {
                pub(in crate::coordinator) dispatched: Vec<DispatchedJob<SizedBytesItem>>,
                pub(in crate::coordinator) cancelled: Vec<JobId>,
                pub(in crate::coordinator) acked: Vec<JobId>,
                pub(in crate::coordinator) reports: VecDeque<WorkerReport<SizedBytesItem>>,
            }

            impl WorkerPort<SizedBytesItem> for SizedBytesWorker {
                fn dispatch(
                    &mut self,
                    job: DispatchedJob<SizedBytesItem>,
                ) -> Result<(), WorkerError> {
                    self.dispatched.push(job);
                    Ok(())
                }

                fn send_cancel(&mut self, job: JobId) {
                    self.cancelled.push(job);
                }

                fn poll_report(&mut self) -> Option<WorkerReport<SizedBytesItem>> {
                    self.reports.pop_front()
                }

                fn acknowledge_report(&mut self, job: JobId) {
                    self.acked.push(job);
                }
            }

            pub(in crate::coordinator) fn build_side_sibling_workflow()
            -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let (p_in, p_side, p_main, p_term, p_exit) = (
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                );
                let t_split = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p_in, None)],
                    vec![p_side, p_main],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t_side = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p_side, None)],
                    vec![p_term],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let t_main = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p_main, None)],
                    vec![p_exit],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let net = PetriNet::try_new(
                    vec![p_in, p_side, p_main, p_term, p_exit],
                    vec![t_split, t_side, t_main],
                )
                .ok()?;
                WorkflowNet::try_new(net, p_in, p_exit, vec![p_term]).ok()
            }

            pub(in crate::coordinator) fn build_side_atomic_fan_in_with_main_workflow()
            -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let (p_in, p_left, p_right, p_left_done, p_right_done, p_main, p_term, p_exit) = (
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                    PlaceId::const_new::<6>(),
                    PlaceId::const_new::<7>(),
                    PlaceId::const_new::<8>(),
                );
                let t_split = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p_in, None)],
                    vec![p_left, p_right, p_main],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t_left = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p_left, None)],
                    vec![p_left_done],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let t_right = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p_right, None)],
                    vec![p_right_done],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let t_join = Transition::try_atomic(
                    TransitionId::const_new::<4>(),
                    vec![
                        InputPort::dependency(p_left_done, None),
                        InputPort::dependency(p_right_done, None),
                    ],
                    vec![p_term],
                    CapabilityId::const_new::<4>(),
                )
                .ok()?;
                let t_main = Transition::try_atomic(
                    TransitionId::const_new::<5>(),
                    vec![InputPort::dependency(p_main, None)],
                    vec![p_exit],
                    CapabilityId::const_new::<5>(),
                )
                .ok()?;
                let net = PetriNet::try_new(
                    vec![p_in, p_left, p_right, p_left_done, p_right_done, p_main, p_term, p_exit],
                    vec![t_split, t_left, t_right, t_join, t_main],
                )
                .ok()?;
                WorkflowNet::try_new(net, p_in, p_exit, vec![p_term]).ok()
            }

            #[test]
            fn retires_oversized_worker_report_without_wedging_siblings_or_cancellation() {
                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                let checked = (|| -> Option<()> {
                    let wf = build_side_sibling_workflow()?;
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ContextStore::<SizedBytesItem>::new(),
                    );
                    let seed = Context::try_new(vec![SizedBytesItem {
                        tag: 1,
                        bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                    }])
                    .ok()?;
                    drop(coord.start_session(SessionId::const_new::<125>(), wf, seed, tag).ok()?);

                    // Run split (j1), then start both side (cap 2) and main (cap 3).
                    let j1 = JobId::const_new::<1>();
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    });
                    for _ in 0..6 {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    let side_job = coord
                        .worker()
                        .dispatched
                        .iter()
                        .find(|d| d.input.capability().as_u16() == 2)?
                        .job_id;
                    let main_job = coord
                        .worker()
                        .dispatched
                        .iter()
                        .find(|d| d.input.capability().as_u16() == 3)?
                        .job_id;

                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: side_job });
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: main_job });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: side_job,
                        outcome: tag,
                        context_delta: vec![SizedBytesItem {
                            tag: 2,
                            bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                        }],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let ctx_len_before = coord.contexts().len();
                    let side_acks_before =
                        coord.worker().acked.iter().filter(|&&job| job == side_job).count();
                    let retired = coord.tick().ok()?;
                    assert!(matches!(
                        retired,
                        TickOutcome::Progressed(ref acc)
                            if matches!(
                                acc.payload(),
                                Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                                    if *job == side_job
                            )
                    ));
                    assert!(coord.pending_report.is_none());
                    assert_eq!(coord.contexts().len(), ctx_len_before);
                    assert_eq!(
                        coord.worker().acked.iter().filter(|&&job| job == side_job).count(),
                        side_acks_before + 1
                    );

                    // Sibling cancellation is NOT blocked by PendingWorkerReport!
                    let mut cancel_branch = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert!(cancel_branch.request_cancel(main_job).is_ok());

                    // Healthy sibling completes and the session finishes cleanly.
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: main_job,
                        outcome: tag,
                        context_delta: vec![SizedBytesItem { tag: 3, bytes: 16 }],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn retires_oversized_atomic_fan_in_without_wedging_healthy_sibling_or_recovery() {
                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                let checked = (|| -> Option<()> {
                    let wf = build_side_atomic_fan_in_with_main_workflow()?;
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ContextStore::<SizedBytesItem>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<126>(), wf, Context::empty(), tag)
                            .ok()?,
                    );

                    let mut join_rejected = false;
                    let mut completed = false;
                    for _ in 0..48 {
                        match coord.tick().ok()? {
                            TickOutcome::Progressed(acc) => match acc.payload() {
                                Fact::JobSubmitted { job, .. } => {
                                    let cap = coord.view().job(*job)?.capability.as_u16();
                                    let delta = match cap {
                                        2 => vec![SizedBytesItem {
                                            tag: 2,
                                            bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                                        }],
                                        3 => vec![SizedBytesItem {
                                            tag: 3,
                                            bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                                        }],
                                        _ => vec![SizedBytesItem { tag: u32::from(cap), bytes: 8 }],
                                    };
                                    coord
                                        .worker_mut()
                                        .reports
                                        .push_back(WorkerReport::Started { job: *job });
                                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                        job: *job,
                                        outcome: tag,
                                        context_delta: delta,
                                        expansion: None,
                                    });
                                }
                                Fact::JobFailed {
                                    job,
                                    reason: FailureKind::ValidationRejected,
                                    ..
                                } if coord.view().job(*job)?.capability.as_u16() == 4 => {
                                    join_rejected = true;
                                }
                                _ => {}
                            },
                            TickOutcome::Completed(_) => {
                                completed = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    assert!(join_rejected);
                    assert!(completed);
                    assert!(
                        coord
                            .worker()
                            .dispatched
                            .iter()
                            .all(|d| d.input.capability().as_u16() != 4)
                    );
                    let recovered = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert!(recovered.view().is_root_exited());
                    assert!(recovered.view().is_all_scopes_drained());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            fn build_recovered_running_oversized_history(
                tag: GuardTag,
            ) -> Option<(InMemoryEventLogStore, ContextStore<SizedBytesItem>)> {
                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
                use symbiote_event_log::Proposal;
                use symbiote_kernel::{Command, ExecutionState};

                let wf = build_side_atomic_fan_in_with_main_workflow()?;
                let mut contexts = ContextStore::<SizedBytesItem>::new();
                let c1 = contexts.intern(Context::empty()).ok()?;
                let c2 = contexts
                    .intern(
                        Context::try_new(vec![SizedBytesItem {
                            tag: 1,
                            bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                        }])
                        .ok()?,
                    )
                    .ok()?;
                let (j1, j2, j3, j4, j5) = (
                    JobId::const_new::<1>(),
                    JobId::const_new::<2>(),
                    JobId::const_new::<3>(),
                    JobId::const_new::<4>(),
                    JobId::const_new::<5>(),
                );
                let mut state = ExecutionState::new();
                let mut store = InMemoryEventLogStore::new();
                let mut seq = 1u64;
                let mut apply = |cmd: Command| -> Option<()> {
                    let eid = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    let acc = state.apply_with_contexts(Proposal::new(eid, cmd), &contexts).ok()?;
                    store.persist_accepted(&acc).ok()?;
                    Some(())
                };
                apply(Command::StartSession {
                    session: SessionId::const_new::<127>(),
                    workflow: wf,
                    initial_context_id: c1,
                    entry_outcome: tag,
                    run_salt: None,
                })?;
                for (job, tr, out) in [
                    (j1, TransitionId::const_new::<1>(), c1),
                    (j2, TransitionId::const_new::<2>(), c2),
                    (j3, TransitionId::const_new::<3>(), c2),
                ] {
                    apply(Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: tr,
                        selected_indices: vec![0],
                    })?;
                    apply(Command::SubmitJob { job, deadline_epoch_ms: None })?;
                    apply(Command::MarkRunning { job })?;
                    apply(Command::ReportSuccess {
                        job,
                        outcome: tag,
                        output_context_id: out,
                        proposed_expansion: None,
                    })?;
                }
                for (job, tr, picks) in [
                    (j4, TransitionId::const_new::<4>(), vec![0, 0]),
                    (j5, TransitionId::const_new::<5>(), vec![0]),
                ] {
                    apply(Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: tr,
                        selected_indices: picks,
                    })?;
                    apply(Command::SubmitJob { job, deadline_epoch_ms: None })?;
                    apply(Command::MarkRunning { job })?;
                }
                Some((store, contexts))
            }

            #[test]
            fn retires_recovered_running_job_with_oversized_derived_input_without_stranding() {
                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let j4 = JobId::const_new::<4>();
                    let j5 = JobId::const_new::<5>();
                    let (store, contexts) = build_recovered_running_oversized_history(tag)?;

                    let mut worker = SizedBytesWorker::default();
                    worker.reports.push_back(WorkerReport::Succeeded {
                        job: j4,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    });
                    let mut coord = Coordinator::recover(
                        store,
                        InMemoryPatternCatalog::new(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        contexts,
                    )
                    .ok()?;

                    let acks_before = coord.worker().acked.iter().filter(|&&j| j == j4).count();
                    let retired = coord.tick().ok()?;
                    assert!(matches!(
                        retired,
                        TickOutcome::Progressed(ref acc)
                            if matches!(
                                acc.payload(),
                                Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                                    if *job == j4
                            )
                    ));
                    assert!(coord.pending_report.is_none());
                    assert_eq!(
                        coord.worker().acked.iter().filter(|&&j| j == j4).count(),
                        acks_before + 1
                    );

                    // Sibling cancellation is not blocked by PendingWorkerReport.
                    let mut cancel_branch = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert!(cancel_branch.request_cancel(j5).is_ok());

                    // Healthy sibling completes and the session drains cleanly.
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j5,
                        outcome: tag,
                        context_delta: vec![SizedBytesItem { tag: 5, bytes: 8 }],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod tick_drain_only {
            use super::*;

            #[test]
            fn drains_in_flight_job_without_submitting_queued_created_jobs() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![
                        CapabilityId::const_new::<1>(),
                        CapabilityId::const_new::<2>(),
                    ])
                    .ok()?;
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    let tag = GuardTag::const_new::<1>();
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );

                    // Create and submit Job 1 via normal ticks.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.worker().dispatched.len(), 1);
                    let j1 = JobId::const_new::<1>();

                    // While Job 1 is Submitted with no report yet, tick_drain_only returns Blocked.
                    assert_eq!(
                        coord.tick_drain_only(),
                        Ok(TickOutcome::Blocked(
                            BlockedCounts::try_new(
                                AdmissionCount::const_new::<1>(),
                                CreatedJobCount::const_new::<0>(),
                            )
                            .ok()?
                        ))
                    );

                    // Deliver Started and Succeeded for Job 1 during drain-only mode.
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["step-1".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                    // Materializes step-2 as Created (structural step), then refuses submission!
                    assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord.tick_drain_only(),
                        Ok(TickOutcome::Blocked(
                            BlockedCounts::try_new(
                                AdmissionCount::const_new::<0>(),
                                CreatedJobCount::const_new::<1>(),
                            )
                            .ok()?
                        ))
                    );
                    assert_eq!(coord.worker().dispatched.len(), 1);
                    assert_eq!(
                        coord.view().job(JobId::const_new::<2>()).map(|r| r.phase),
                        Some(JobPhase::Created)
                    );

                    // Store failure propagates cleanly from tick_drain_only.
                    let mut failing = Coordinator::new(
                        FailingStore::new(false, false, false),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    let one_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    drop(
                        failing
                            .start_session(
                                SessionId::const_new::<2>(),
                                one_wf,
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                    );
                    failing.store_mut().fail_accept = true;
                    assert!(matches!(failing.tick_drain_only(), Err(RuntimeError::Store(_))));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod tick_with_mode {
            use super::*;

            #[test]
            fn routes_normal_to_submit_and_drain_only_to_quiesce() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        MockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    let tag = GuardTag::const_new::<1>();
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );

                    // Materialize Job 1 in DrainOnly mode, then verify DrainOnly does NOT submit it.
                    assert_eq!(
                        coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    assert_eq!(
                        coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                        Ok(TickKind::Blocked)
                    );
                    assert_eq!(coord.worker().dispatched.len(), 0);

                    // Normal mode submits Job 1; DrainOnly completes once reports arrive.
                    assert_eq!(
                        coord.tick_with_mode(TickMode::Normal).map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    assert_eq!(coord.worker().dispatched.len(), 1);
                    let j1 = JobId::const_new::<1>();
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["done".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(
                        coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    assert_eq!(
                        coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    assert_eq!(
                        coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                        Ok(TickKind::Completed)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextStore};
    use symbiote_event_log::EventId;
    use symbiote_kernel::{
        CapabilityId, ExecutionState, Fact, FailureKind, JobId, JobPhase, RetrySafetyEvidence,
        RetryWitnessId, SessionId,
    };
    use symbiote_petri::GuardTag;
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::{Coordinator, RuntimeError, TickOutcome};
    use crate::domain::{
        SessionBinding, TickKind, TickMode, WorkerJobOwnership, WorkerSessionError,
        WorkerSessionSlot,
    };
    use crate::env::DeterministicEnv;
    use crate::event_store::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
    use crate::worker::{DispatchedJob, WorkerError, WorkerPort, WorkerReport};

    #[derive(Default, Clone)]
    struct PropDurableWorker {
        session: WorkerSessionSlot,
        reports: VecDeque<WorkerReport<u16>>,
        unacked: Option<WorkerReport<u16>>,
        owned: bool,
    }

    impl WorkerPort<u16> for PropDurableWorker {
        fn dispatch(&mut self, job: DispatchedJob<u16>) -> Result<(), WorkerError> {
            self.owned = true;
            self.reports.push_back(WorkerReport::Started { job: job.job_id });
            self.reports.push_back(WorkerReport::Succeeded {
                job: job.job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec![job.input.capability().as_u16()],
                expansion: None,
            });
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId) {}

        fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
            if let Some(rep) = self.unacked.take() {
                return Some(rep);
            }
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<u16>> {
            if let Some(rep) = self.unacked.as_ref() {
                return Some(rep.clone());
            }
            let next = self.reports.pop_front()?;
            self.unacked = Some(next.clone());
            Some(next)
        }

        fn acknowledge_report(&mut self, job: JobId) {
            if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                self.unacked = None;
            }
        }

        fn unacknowledged_report(&self) -> Option<WorkerReport<u16>> {
            self.unacked.clone()
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.owned
                && (self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
                    || self.reports.iter().any(|r| r.job_id() == job))
            {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }

        fn session_binding(&self) -> Option<SessionBinding> {
            self.session.binding()
        }

        fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
            self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
        }
    }

    #[derive(Default)]
    struct TransientFaultStore {
        inner: InMemoryEventLogStore,
        fail_next: bool,
        fail_next_reject: bool,
    }

    impl EventLogStore for TransientFaultStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            self.inner.load_snapshot()
        }

        fn persist_accepted(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            if self.fail_next {
                self.fail_next = false;
                return Err(StoreError::Backend("transient".to_owned()));
            }
            self.inner.persist_accepted(event)
        }

        fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
            if self.fail_next_reject {
                self.fail_next_reject = false;
                return Err(StoreError::Backend("transient-reject".to_owned()));
            }
            self.inner.persist_rejected(id, reason)
        }
    }

    #[derive(Default)]
    struct AutoWorker {
        reports: VecDeque<WorkerReport<u16>>,
    }

    impl WorkerPort<u16> for AutoWorker {
        fn dispatch(&mut self, job: DispatchedJob<u16>) -> Result<(), WorkerError> {
            self.reports.push_back(WorkerReport::Started { job: job.job_id });
            self.reports.push_back(WorkerReport::Succeeded {
                job: job.job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec![job.input.capability().as_u16()],
                expansion: None,
            });
            Ok(())
        }

        fn send_cancel(&mut self, _job: symbiote_kernel::JobId) {}

        fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
            self.reports.pop_front()
        }
    }

    pub(in crate::coordinator) mod coordinator {
        use super::*;

        proptest! {
            #[test]
            fn completes_any_linear_sequence_and_accumulates_exact_context(
                caps in prop::collection::vec(1u16..=64, 1..=8),
                cap_bound in 1usize..=4,
            ) {
                let cap_ids: Vec<CapabilityId> = caps
                    .iter()
                    .filter_map(|&raw| CapabilityId::try_new(raw).ok())
                    .collect();
                let checked = sequence(cap_ids).ok().zip(Capacity::try_new(cap_bound).ok()).map(
                    |(wf, capacity)| {
                        let mut worker = AutoWorker::default();
                        worker.send_cancel(symbiote_kernel::JobId::const_new::<1>());
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            worker,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(capacity, CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        let started = coord.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        );
                        let completed = (0..128).find_map(|_| match coord.tick() {
                            Ok(TickOutcome::Completed(toks)) => Some(toks),
                            _ => None,
                        });
                        let final_items = completed
                            .as_ref()
                            .and_then(|toks| toks.first())
                            .and_then(|t| coord.contexts().get(*t.data()))
                            .map(|ctx| ctx.items().to_vec());
                        (started.is_ok(), completed.map(|t| t.len()), final_items)
                    },
                );
                prop_assert_eq!(checked, Some((true, Some(1), Some(caps))));
            }

            #[test]
            fn transient_persist_failures_preserve_store_replay_parity(
                caps in prop::collection::vec(1u16..=64, 1..=4),
                fail_start in any::<bool>(),
                fail_step in 0usize..16,
            ) {
                let cap_ids: Vec<CapabilityId> = caps
                    .iter()
                    .filter_map(|&raw| CapabilityId::try_new(raw).ok())
                    .collect();
                if let Ok(wf) = sequence(cap_ids) {
                    let mut coord = Coordinator::new(
                        TransientFaultStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next: fail_start,
                            fail_next_reject: false,
                        },
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.store().load_snapshot().is_ok());
                    if let Ok(unused_rej) = EventId::try_new(9, 1) {
                        let mut rej_probe = TransientFaultStore::default();
                        prop_assert_eq!(rej_probe.persist_rejected(unused_rej, "unused"), Ok(()));
                    }
                    let start = coord.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    );
                    if fail_start {
                        prop_assert_eq!(
                            start,
                            Err(RuntimeError::Store(StoreError::Backend("transient".to_owned())))
                        );
                        prop_assert_eq!(coord.view().session_id(), None);
                        prop_assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                        prop_assert!(
                            coord
                                .start_session(
                                    SessionId::const_new::<1>(),
                                    wf,
                                    Context::empty(),
                                    GuardTag::const_new::<1>(),
                                )
                                .is_ok()
                        );
                    } else {
                        prop_assert!(start.is_ok());
                    }

                    let mut completed_tokens = None;
                    for step in 0..32 {
                        if step == fail_step {
                            coord.store_mut().fail_next = true;
                        }
                        let accepted_before = coord.view().event_log().accepted().len();
                        let res = coord.tick();
                        match res {
                            Err(_) => {
                                prop_assert_eq!(
                                    coord.view().event_log().accepted().len(),
                                    accepted_before
                                );
                            }
                            Ok(TickOutcome::Completed(toks)) => {
                                completed_tokens = Some(toks);
                                break;
                            }
                            Ok(_) => {}
                        }
                        let replayed = ExecutionState::replay(coord.store().inner.accepted());
                        prop_assert!(replayed.is_ok());
                        if let Ok(replayed_state) = replayed {
                            prop_assert_eq!(
                                replayed_state.view().event_log().accepted(),
                                coord.view().event_log().accepted()
                            );
                        }
                    }

                    let final_items = completed_tokens
                        .as_ref()
                        .and_then(|toks| toks.first())
                        .and_then(|t| coord.contexts().get(*t.data()))
                        .map(|ctx| ctx.items().to_vec());
                    prop_assert_eq!(completed_tokens.map(|t| t.len()), Some(1));
                    prop_assert_eq!(final_items, Some(caps));
                    let replayed = ExecutionState::replay(coord.store().inner.accepted());
                    prop_assert_eq!(
                        replayed.map(|st| st.view().event_log().accepted().to_vec()),
                        Ok(coord.view().event_log().accepted().to_vec())
                    );
                }
            }

            #[test]
            fn crash_after_failed_report_persist_always_recovers_without_stranding(
                cap_raw in 1u16..=64,
                retain_worker in any::<bool>(),
                fail_on_running in any::<bool>(),
            ) {
                let Ok(cap) = CapabilityId::try_new(cap_raw) else {
                    return Err(TestCaseError::fail(format!(
                        "invalid generated CapabilityId {cap_raw}"
                    )));
                };
                let Ok(wf) = sequence(vec![cap]) else {
                    return Err(TestCaseError::fail("sequence workflow construction must succeed"));
                };
                let mut before = Coordinator::new(
                    TransientFaultStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_next: false,
                        fail_next_reject: false,
                    },
                    InMemoryPatternCatalog::new(),
                    PropDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(
                    before
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                // CreateJob(1), SubmitJob(1).
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                if fail_on_running {
                    // Started(1) succeeds, then Succeeded(1) fails store persist.
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                before.store_mut().fail_next = true;
                prop_assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));

                let recovered_worker = if retain_worker {
                    before.worker().clone()
                } else {
                    PropDurableWorker::default()
                };
                let recovered = Coordinator::recover(
                    before.store().inner.clone(),
                    InMemoryPatternCatalog::new(),
                    recovered_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                );
                let mut after = match recovered {
                    Ok(after) => after,
                    Err(err) => {
                        return Err(TestCaseError::fail(format!(
                            "Coordinator::recover must succeed, got {err:?}"
                        )));
                    }
                };
                let j1 = JobId::const_new::<1>();
                if retain_worker {
                    let mut completed = false;
                    for _ in 0..6 {
                        match after.tick() {
                            Ok(TickOutcome::Completed(_)) => {
                                completed = true;
                                break;
                            }
                            Ok(TickOutcome::Progressed(_)) => {}
                            other => {
                                return Err(TestCaseError::fail(format!(
                                    "expected Progressed or Completed during retained recovery, got {other:?}"
                                )));
                            }
                        }
                    }
                    prop_assert!(completed);
                } else {
                    let first = after.tick();
                    prop_assert_eq!(first.map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(
                        after.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::InDoubt)
                    );
                    let evidence = RetrySafetyEvidence::typed_semantics(
                        RetryWitnessId::const_new::<1>(),
                    );
                    after.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
                        job: j1,
                        evidence,
                    });
                    let evidence_tick = after.tick();
                    let Ok(TickOutcome::Progressed(ev)) = evidence_tick else {
                        return Err(TestCaseError::fail(format!(
                            "expected Progressed for RetryEvidence tick, got {evidence_tick:?}"
                        )));
                    };
                    prop_assert!(after.retry_job(j1, ev.id()).is_ok());
                    let mut completed = false;
                    for _ in 0..8 {
                        match after.tick() {
                            Ok(TickOutcome::Completed(_)) => {
                                completed = true;
                                break;
                            }
                            Ok(TickOutcome::Progressed(_)) => {}
                            other => {
                                return Err(TestCaseError::fail(format!(
                                    "expected Progressed or Completed during retried recovery, got {other:?}"
                                )));
                            }
                        }
                    }
                    prop_assert!(completed);
                }
                prop_assert_eq!(
                    ExecutionState::replay(after.store().accepted())
                        .map(|st| st.view().event_log().accepted().to_vec()),
                    Ok(after.view().event_log().accepted().to_vec())
                );
            }

            #[test]
            fn recovered_cancel_observed_reconciles_to_cancelled_when_unowned_or_waits_when_owned(
                cap_raw in 1u16..=64,
                retain_worker in any::<bool>(),
            ) {
                if let Ok(cap) = CapabilityId::try_new(cap_raw)
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut before = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(before.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert!(before.request_cancel(j1).is_ok());
                    // Replace queued Succeeded with CancelAcknowledged so Job enters CancelObserved.
                    before.worker_mut().reports.clear();
                    before
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(
                        before.view().job(j1).map(|r| r.phase),
                        Some(JobPhase::CancelObserved)
                    );

                    let mut recovered_worker = PropDurableWorker::default();
                    if retain_worker {
                        recovered_worker.owned = true;
                        recovered_worker.reports.push_back(WorkerReport::Failed {
                            job: j1,
                            reason: FailureKind::TimedOut,
                        });
                    }
                    let recovered = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::new(),
                        recovered_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    );
                    prop_assert!(recovered.is_ok());
                    if let Ok(mut after) = recovered {
                        let outcome = after.tick();
                        prop_assert_eq!(outcome.as_ref().map(TickOutcome::kind), Ok(TickKind::Progressed));
                        let expected_phase = if retain_worker {
                            JobPhase::Failed
                        } else {
                            JobPhase::Cancelled
                        };
                        prop_assert_eq!(after.view().job(j1).map(|r| r.phase), Some(expected_phase));
                        prop_assert_eq!(after.view().admission_count(), 0);
                        let saw_in_doubt = after
                            .view()
                            .event_log()
                            .accepted()
                            .iter()
                            .any(|acc| matches!(acc.payload(), Fact::JobInDoubt { .. }));
                        prop_assert!(!saw_in_doubt);
                        prop_assert_eq!(
                            ExecutionState::replay(after.store().accepted())
                                .map(|st| st.view().event_log().accepted().to_vec()),
                            Ok(after.view().event_log().accepted().to_vec())
                        );
                    }
                }
            }
        }

        mod mark_in_doubt {
            use super::*;

            #[derive(Default)]
            struct PropRejectWorker {
                reject_dispatch: bool,
                reports: VecDeque<WorkerReport<u16>>,
            }

            impl WorkerPort<u16> for PropRejectWorker {
                fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
                    if self.reject_dispatch {
                        return Err(WorkerError::DispatchRejected("offline".to_owned()));
                    }
                    Ok(())
                }

                fn send_cancel(&mut self, _job: JobId) {}

                fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
                    self.reports.pop_front()
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn enforces_pending_report_ownership_dispatch_and_recovery_cleanup(
                    cap_raw in 1u16..=64,
                    mark_running_first in any::<bool>(),
                ) {
                    if let Ok(cap) = CapabilityId::try_new(cap_raw)
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();

                        // 1. Owned job rejects mark_in_doubt with WorkerStillOwnsJob and completes cleanly.
                        let mut owned = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(owned.start_session(
                            SessionId::const_new::<1>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        if mark_running_first {
                            prop_assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                        prop_assert_eq!(
                            owned.mark_in_doubt(j1),
                            Err(RuntimeError::WorkerStillOwnsJob(j1))
                        );

                        // 2. Buffered pending_report rejects mark_in_doubt with PendingWorkerReport
                        //    and completes cleanly once retried.
                        let mut pending = Coordinator::new(
                            TransientFaultStore {
                                inner: InMemoryEventLogStore::new(),
                                fail_next: false,
                                fail_next_reject: false,
                            },
                            InMemoryPatternCatalog::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(pending.start_session(
                            SessionId::const_new::<2>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        pending.store_mut().fail_next = true;
                        prop_assert!(matches!(pending.tick(), Err(RuntimeError::Store(_))));
                        prop_assert_eq!(
                            pending.mark_in_doubt(j1),
                            Err(RuntimeError::PendingWorkerReport(j1))
                        );
                        prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                        // 3. PendingDispatchFailure blocks mark_in_doubt; after crash recovery with
                        //    an unowned worker, mark_in_doubt persists JobInDoubt and removes j1
                        //    from recovered_jobs so Reconciled stays Running.
                        let mut rejecting = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            PropRejectWorker { reject_dispatch: true, reports: VecDeque::new() },
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(rejecting.start_session(
                            SessionId::const_new::<3>(),
                            wf,
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(rejecting.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert!(matches!(rejecting.tick(), Err(RuntimeError::Worker(_))));
                        prop_assert_eq!(
                            rejecting.mark_in_doubt(j1),
                            Err(RuntimeError::PendingDispatchFailure(j1))
                        );

                        let recovered = Coordinator::recover(
                            rejecting.store().clone(),
                            InMemoryPatternCatalog::new(),
                            PropRejectWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            rejecting.contexts().clone(),
                        );
                        prop_assert!(recovered.is_ok());
                        if let Ok(mut rec) = recovered {
                            let marked = rec.mark_in_doubt(j1);
                            let is_in_doubt = matches!(
                                marked,
                                Ok(ref acc)
                                    if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
                            );
                            prop_assert!(is_in_doubt);
                            prop_assert_eq!(rec.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                            rec.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                            prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                            prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                            prop_assert_eq!(rec.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                        }
                    }
                }
            }
        }

        mod retry_job {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn blocks_while_pending_report_awaits_flush_and_reconciles_on_tick(
                    cap_raw in 1u16..=64,
                    witness_raw in 1u64..=10_000,
                ) {
                    if let (Ok(cap), Ok(witness_id)) =
                        (CapabilityId::try_new(cap_raw), RetryWitnessId::try_new(witness_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            TransientFaultStore {
                                inner: InMemoryEventLogStore::new(),
                                fail_next: false,
                                fail_next_reject: false,
                            },
                            InMemoryPatternCatalog::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert!(coord.mark_in_doubt(j1).is_ok());
                        let evidence = RetrySafetyEvidence::typed_semantics(witness_id);
                        let recorded = coord.record_retry_evidence(j1, evidence);
                        prop_assert!(recorded.is_ok());
                        if let Ok(ev_acc) = recorded {
                            coord.worker_mut().reports.clear();
                            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                            coord.store_mut().fail_next = true;
                            prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                            prop_assert_eq!(
                                coord.retry_job(j1, ev_acc.id()),
                                Err(RuntimeError::PendingWorkerReport(j1))
                            );
                            prop_assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));
                            prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                            prop_assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                        }
                    }
                }
            }
        }

        mod record_retry_evidence {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn records_any_valid_witness_and_authorizes_retry(
                    witness_raw in 1u64..=10_000,
                    use_explicit in any::<bool>(),
                ) {
                    if let (Ok(wf), Ok(witness_id)) = (
                        sequence(vec![CapabilityId::const_new::<1>()]),
                        RetryWitnessId::try_new(witness_raw),
                    ) {
                        let evidence = if use_explicit {
                            RetrySafetyEvidence::explicit_policy(witness_id)
                        } else {
                            RetrySafetyEvidence::typed_semantics(witness_id)
                        };
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::new(),
                        );
                        prop_assert!(coord.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        ).is_ok());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        let j1 = JobId::const_new::<1>();
                        prop_assert!(coord.mark_in_doubt(j1).is_ok());
                        let recorded = coord.record_retry_evidence(j1, evidence);
                        prop_assert!(recorded.is_ok());
                        if let Ok(acc) = recorded {
                            prop_assert_eq!(coord.view().retry_evidence(j1, acc.id()), Some(&evidence));
                            prop_assert!(coord.retry_job(j1, acc.id()).is_ok());
                        }
                    }
                }

                #[test]
                fn blocks_while_pending_report_awaits_flush(
                    cap_raw in 1u16..=64,
                    witness_raw in 1u64..=10_000,
                ) {
                    if let (Ok(cap), Ok(witness_id)) =
                        (CapabilityId::try_new(cap_raw), RetryWitnessId::try_new(witness_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            TransientFaultStore {
                                inner: InMemoryEventLogStore::new(),
                                fail_next: false,
                                fail_next_reject: false,
                            },
                            InMemoryPatternCatalog::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert!(coord.mark_in_doubt(j1).is_ok());
                        coord.worker_mut().reports.clear();
                        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                        coord.store_mut().fail_next = true;
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                        let evidence = RetrySafetyEvidence::typed_semantics(witness_id);
                        prop_assert_eq!(
                            coord.record_retry_evidence(j1, evidence),
                            Err(RuntimeError::PendingWorkerReport(j1))
                        );
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
                    }
                }
            }
        }

        mod request_cancel {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn blocks_while_premature_cancel_ack_refusal_awaits_flush(
                    cap_raw in 1u16..=64,
                    delta_item in any::<u16>(),
                ) {
                    if let Ok(cap) = CapabilityId::try_new(cap_raw)
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            TransientFaultStore {
                                inner: InMemoryEventLogStore::new(),
                                fail_next: false,
                                fail_next_reject: false,
                            },
                            InMemoryPatternCatalog::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        coord.worker_mut().reports.clear();
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                        coord.store_mut().fail_next_reject = true;
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                        prop_assert_eq!(
                            coord.request_cancel(j1),
                            Err(RuntimeError::PendingWorkerReport(j1))
                        );
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                        prop_assert!(coord.request_cancel(j1).is_ok());
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec![delta_item],
                            expansion: None,
                        });
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                        prop_assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                    }
                }
            }
        }

        mod recover {
            use super::*;

            #[derive(Default)]
            struct CancelSpyWorker {
                cancelled: Vec<JobId>,
                reports: VecDeque<WorkerReport<u16>>,
            }

            impl WorkerPort<u16> for CancelSpyWorker {
                fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
                    Ok(())
                }

                fn send_cancel(&mut self, job: JobId) {
                    self.cancelled.push(job);
                }

                fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
                    self.reports.pop_front()
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn redelivers_outstanding_cancel_on_every_restart(
                    cap_raw in 1u16..=64,
                    mark_running in any::<bool>(),
                    restarts in 1usize..=3,
                ) {
                    if let Ok(cap) = CapabilityId::try_new(cap_raw)
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut before = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(before.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            tag,
                        ).is_ok());
                        prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        if mark_running {
                            before.worker_mut().reports.clear();
                            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                            prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                        prop_assert!(before.request_cancel(j1).is_ok());

                        let mut spy = CancelSpyWorker::default();
                        for expected_count in 1..=restarts {
                            let recovered = Coordinator::recover(
                                before.store().clone(),
                                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                                spy,
                                DeterministicEnv::new(),
                                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                                before.contexts().clone(),
                            );
                            prop_assert!(recovered.is_ok());
                            let Ok(mut coord) = recovered else {
                                break;
                            };
                            prop_assert_eq!(coord.worker().cancelled.len(), expected_count);
                            prop_assert!(coord.worker().cancelled.iter().all(|id| *id == j1));
                            spy = core::mem::take(coord.worker_mut());
                        }
                    }
                }

                #[test]
                fn redelivers_outstanding_cancel_after_worker_mut_replacement(
                    cap_raw in 1u16..=64,
                    mark_running in any::<bool>(),
                ) {
                    if let Ok(cap) = CapabilityId::try_new(cap_raw)
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            CancelSpyWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                tag,
                            )
                            .is_ok());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        if mark_running {
                            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                            prop_assert_eq!(
                                coord.view().job(j1).map(|r| r.phase),
                                Some(JobPhase::Running)
                            );
                        } else {
                            prop_assert_eq!(
                                coord.view().job(j1).map(|r| r.phase),
                                Some(JobPhase::Submitted)
                            );
                        }
                        prop_assert!(coord.request_cancel(j1).is_ok());
                        prop_assert_eq!(coord.worker().cancelled.as_slice(), &[j1]);

                        // Replacing worker via worker_mut triggers cancel redelivery on next tick.
                        *coord.worker_mut() = CancelSpyWorker::default();
                        prop_assert!(coord.worker().cancelled.is_empty());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                        prop_assert_eq!(coord.worker().cancelled.as_slice(), &[j1]);
                    }
                }

                #[test]
                fn rejects_retained_worker_from_distinct_session_origin(
                    sid_a_raw in 1u64..=100,
                    sid_b_raw in 1u64..=100,
                    goal_a in any::<u16>(),
                    goal_b in any::<u16>(),
                ) {
                    prop_assume!(sid_a_raw != sid_b_raw || goal_a != goal_b);
                    if let (Ok(sid_a), Ok(sid_b), Ok(wf), Ok(ctx_a), Ok(ctx_b)) = (
                        SessionId::try_new(sid_a_raw),
                        SessionId::try_new(sid_b_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                        Context::try_new(vec![goal_a]),
                        Context::try_new(vec![goal_b]),
                    ) {
                        let tag = GuardTag::const_new::<1>();
                        let mut a = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(a.start_session(sid_a, wf.clone(), ctx_a, tag).is_ok());

                        let mut b = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(b.start_session(sid_b, wf, ctx_b, tag).is_ok());

                        let expected_a = a.session_binding();
                        let expected_b = b.session_binding();
                        prop_assert!(expected_a.is_some());
                        prop_assert!(expected_b.is_some());
                        prop_assert_ne!(expected_a, expected_b);

                        let foreign = a.worker().clone();
                        let rec_err = Coordinator::recover(
                            b.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            foreign,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                        );
                        prop_assert_eq!(
                            rec_err.err(),
                            expected_a.map(|actual| RuntimeError::WorkerSessionMismatch {
                                expected: expected_b,
                                actual,
                            })
                        );
                    }
                }

                #[test]
                fn retains_verified_provenance_cache_for_any_prefix_depth(
                    prefix_steps in 1usize..=5,
                ) {
                    let built =
                        crate::coordinator::tests::coordinator::recover::run_prefix_fork_join_to_created_join(
                            prefix_steps,
                        );
                    prop_assert!(built.is_some());
                    if let Some((store, contexts, join_job, eq_count)) = built {
                        let recovered = Coordinator::recover(
                            store,
                            InMemoryPatternCatalog::new(),
                            crate::coordinator::tests::coordinator::recover::EqCountingWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                            contexts,
                        );
                        prop_assert!(recovered.is_ok());
                        if let Ok(mut recovered) = recovered {
                            eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                            prop_assert_eq!(
                                recovered.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                            prop_assert_eq!(
                                eq_count.load(core::sync::atomic::Ordering::SeqCst),
                                0
                            );
                            let dispatched = recovered.worker().dispatched.first().cloned();
                            prop_assert!(dispatched.is_some());

                            let unchecked = symbiote_kernel::ExecutionState::replay(
                                recovered.view().event_log().accepted(),
                            );
                            prop_assert!(unchecked.is_ok());
                            if let (Some(dispatched), Ok(unchecked)) = (dispatched, unchecked) {
                                prop_assert_eq!(dispatched.job_id, join_job);
                                eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                                let unchecked_input = unchecked
                                    .derive_effective_input(join_job, recovered.contexts());
                                prop_assert!(
                                    eq_count.load(core::sync::atomic::Ordering::SeqCst) > 0
                                );
                                prop_assert_eq!(
                                    unchecked_input.ok().map(|i| i.context().clone()),
                                    Some(dispatched.input.context().clone())
                                );
                            }
                        }
                    }
                }
            }
        }

        mod try_recover {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn returns_foreign_worker_intact_across_any_distinct_run_salts(
                    salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                    salt_b_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    prop_assume!(salt_a_raw != salt_b_raw);
                    if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                        core::num::NonZeroU64::new(salt_a_raw),
                        core::num::NonZeroU64::new(salt_b_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) && let (Ok(salt_a), Ok(salt_b)) = (
                        crate::domain::SessionRunSalt::try_new(nz_a),
                        crate::domain::SessionRunSalt::try_new(nz_b),
                    ) {
                        let sid = SessionId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let Ok(mut a) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_a) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(a.start_session(sid, wf.clone(), Context::empty(), tag).is_ok());

                        let Ok(mut b) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_b) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(b.start_session(sid, wf, Context::empty(), tag).is_ok());

                        let binding_a = a.session_binding();
                        let binding_b = b.session_binding();
                        let res = Coordinator::try_recover(
                            b.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            a.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                        );
                        let Err((returned, err)) = res else {
                            prop_assert!(false, "expected mismatch");
                            return Ok(());
                        };
                        prop_assert_eq!(returned.session_binding(), binding_a);
                        prop_assert_eq!(
                            Some(err),
                            binding_a.map(|actual| RuntimeError::WorkerSessionMismatch {
                                expected: binding_b,
                                actual,
                            })
                        );
                    }
                }

                #[test]
                fn preserves_unresolved_unacknowledged_success_across_pre_tick_worker_swap(
                    raw_sid in 1u64..=1_000,
                    cap_raw in 1u16..=64,
                ) {
                    if let (Ok(sid), Ok(cap)) =
                        (SessionId::try_new(raw_sid), CapabilityId::try_new(cap_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            TransientFaultStore::default(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                        // Create, submit (auto-queues Started+Succeeded), persist Started.
                        for _ in 0..3 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        coord.store_mut().fail_next = true;
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                        prop_assert!(coord.worker().unacknowledged_report().is_some());

                        let Some(binding) = coord.session_binding() else {
                            prop_assert!(false, "expected session binding");
                            return Ok(());
                        };
                        let Ok(mut recovered) = Coordinator::try_recover_with_context_sink(
                            coord.store().inner.clone(),
                            InMemoryPatternCatalog::new(),
                            coord.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "recovery must succeed");
                            return Ok(());
                        };

                        let mut empty = PropDurableWorker::default();
                        prop_assert_eq!(empty.bind_session(binding), Ok(()));
                        *recovered.worker_mut() = empty;

                        prop_assert_eq!(
                            recovered.mark_in_doubt(j1),
                            Err(RuntimeError::PendingWorkerReport(j1))
                        );
                        prop_assert_eq!(
                            recovered.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            recovered.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Succeeded)
                        );
                        prop_assert_eq!(
                            recovered.tick().map(|o| o.kind()),
                            Ok(TickKind::Completed)
                        );
                    }
                }
            }
        }

        mod try_recover_with_context_sink {
            use super::*;

            #[derive(Debug, Clone, PartialEq, Eq)]
            struct PropCollidingItem(u32);

            impl core::hash::Hash for PropCollidingItem {
                fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                    state.write_u8(0);
                }
            }

            impl symbiote_context::ContextItemBytes for PropCollidingItem {
                fn context_item_bytes(&self) -> usize {
                    4
                }
            }

            #[derive(Default, Clone)]
            struct PropCollidingWorker {
                reports: VecDeque<WorkerReport<PropCollidingItem>>,
                unacked: Option<WorkerReport<PropCollidingItem>>,
                session: WorkerSessionSlot,
            }

            impl WorkerPort<PropCollidingItem> for PropCollidingWorker {
                fn dispatch(
                    &mut self,
                    _job: DispatchedJob<PropCollidingItem>,
                ) -> Result<(), WorkerError> {
                    Ok(())
                }

                fn send_cancel(&mut self, _job: JobId) {}

                fn poll_report(&mut self) -> Option<WorkerReport<PropCollidingItem>> {
                    if let Some(rep) = self.unacked.take() {
                        return Some(rep);
                    }
                    self.reports.pop_front()
                }

                fn poll_durable_report(&mut self) -> Option<WorkerReport<PropCollidingItem>> {
                    if let Some(rep) = self.unacked.as_ref() {
                        return Some(rep.clone());
                    }
                    let next = self.reports.pop_front()?;
                    self.unacked = Some(next.clone());
                    Some(next)
                }

                fn acknowledge_report(&mut self, job: JobId) {
                    if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                        self.unacked = None;
                    }
                }

                fn unacknowledged_report(&self) -> Option<WorkerReport<PropCollidingItem>> {
                    self.unacked.clone()
                }

                fn session_binding(&self) -> Option<SessionBinding> {
                    self.session.binding()
                }

                fn bind_session(
                    &mut self,
                    binding: SessionBinding,
                ) -> Result<(), WorkerSessionError> {
                    self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
                }
            }

            #[derive(Default)]
            struct PropTokenCancelSpy {
                tokens: Vec<(JobId, EventId)>,
                bare_cancels: Vec<JobId>,
            }

            impl WorkerPort<u16> for PropTokenCancelSpy {
                fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
                    Ok(())
                }

                fn send_cancel(&mut self, job: JobId) {
                    self.bare_cancels.push(job);
                }

                fn send_cancel_with_token(&mut self, job: JobId, cancel_event: EventId) {
                    self.tokens.push((job, cancel_event));
                }

                fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
                    None
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn distinct_run_salts_separate_identical_restarts_and_preserve_foreign_worker(
                    salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                    salt_b_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    prop_assume!(salt_a_raw != salt_b_raw);
                    if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                        core::num::NonZeroU64::new(salt_a_raw),
                        core::num::NonZeroU64::new(salt_b_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) && let (Ok(salt_a), Ok(salt_b)) = (
                        crate::domain::SessionRunSalt::try_new(nz_a),
                        crate::domain::SessionRunSalt::try_new(nz_b),
                    ) {
                        let sid = SessionId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let Ok(mut a) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_a) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(a.start_session(sid, wf.clone(), Context::empty(), tag).is_ok());

                        let Ok(mut b) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_b) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(b.start_session(sid, wf, Context::empty(), tag).is_ok());

                        let binding_a = a.session_binding();
                        let binding_b = b.session_binding();
                        prop_assert_ne!(binding_a, binding_b);

                        let res = Coordinator::try_recover_with_context_sink(
                            b.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            a.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        );
                        let Err((returned, err)) = res else {
                            prop_assert!(false, "expected mismatch");
                            return Ok(());
                        };
                        prop_assert_eq!(returned.session_binding(), binding_a);
                        prop_assert_eq!(
                            Some(err),
                            binding_a.map(|actual| RuntimeError::WorkerSessionMismatch {
                                expected: binding_b,
                                actual,
                            })
                        );
                    }
                }

                #[test]
                fn preserves_unresolved_unacknowledged_success_across_pre_tick_worker_swap(
                    raw_sid in 1u64..=1_000,
                    cap_raw in 1u16..=64,
                ) {
                    if let (Ok(sid), Ok(cap)) =
                        (SessionId::try_new(raw_sid), CapabilityId::try_new(cap_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            TransientFaultStore::default(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                        // Create, submit (auto-queues Started+Succeeded), persist Started.
                        for _ in 0..3 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        coord.store_mut().fail_next = true;
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                        prop_assert!(coord.worker().unacknowledged_report().is_some());

                        let Some(binding) = coord.session_binding() else {
                            prop_assert!(false, "expected session binding");
                            return Ok(());
                        };
                        let Ok(mut recovered) = Coordinator::try_recover_with_context_sink(
                            coord.store().inner.clone(),
                            InMemoryPatternCatalog::new(),
                            coord.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "recovery must succeed");
                            return Ok(());
                        };

                        let mut empty = PropDurableWorker::default();
                        prop_assert_eq!(empty.bind_session(binding), Ok(()));
                        *recovered.worker_mut() = empty;

                        prop_assert_eq!(
                            recovered.mark_in_doubt(j1),
                            Err(RuntimeError::PendingWorkerReport(j1))
                        );
                        prop_assert_eq!(
                            recovered.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            recovered.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Succeeded)
                        );
                        prop_assert_eq!(
                            recovered.tick().map(|o| o.kind()),
                            Ok(TickKind::Completed)
                        );
                    }
                }

                #[test]
                fn redelivers_cancel_token_for_failed_after_cancel_observed(
                    raw_sid in 1u64..=1_000,
                    cap_raw in 1u16..=64,
                ) {
                    if let (Ok(sid), Ok(cap)) =
                        (SessionId::try_new(raw_sid), CapabilityId::try_new(cap_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                        for _ in 0..3 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        let Ok(cancel_acc) = coord.request_cancel(j1) else {
                            prop_assert!(false, "request_cancel must succeed");
                            return Ok(());
                        };
                        coord.worker_mut().reports.clear();
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                        coord.worker_mut().reports.push_back(WorkerReport::Failed {
                            job: j1,
                            reason: FailureKind::TimedOut,
                        });
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            coord.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Failed)
                        );

                        let Ok(recovered) = Coordinator::try_recover_with_context_sink(
                            coord.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropTokenCancelSpy::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "recovery must succeed");
                            return Ok(());
                        };
                        prop_assert_eq!(recovered.worker().tokens.as_slice(), &[(j1, cancel_acc.id())]);
                        prop_assert!(recovered.worker().bare_cancels.is_empty());
                    }
                }

                #[test]
                fn fences_superseded_retried_job_via_send_cancel_on_recovery(
                    raw_sid in 1u64..=1_000,
                    cap_raw in 1u16..=64,
                ) {
                    if let (Ok(sid), Ok(cap)) =
                        (SessionId::try_new(raw_sid), CapabilityId::try_new(cap_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let evidence =
                            RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<77>());
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                        for _ in 0..3 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        // Recover with an empty worker, mark InDoubt, authorize retry, and supersede j1.
                        let Ok(mut empty_rec) = Coordinator::try_recover_with_context_sink(
                            coord.store().clone(),
                            InMemoryPatternCatalog::new(),
                            PropTokenCancelSpy::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "empty recovery must succeed");
                            return Ok(());
                        };
                        prop_assert!(empty_rec.mark_in_doubt(j1).is_ok());
                        let Ok(ev) = empty_rec.record_retry_evidence(j1, evidence) else {
                            prop_assert!(false, "record_retry_evidence must succeed");
                            return Ok(());
                        };
                        prop_assert!(empty_rec.retry_job(j1, ev.id()).is_ok());
                        prop_assert_eq!(
                            empty_rec.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Retried)
                        );

                        let Ok(reattached) = Coordinator::try_recover_with_context_sink(
                            empty_rec.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropTokenCancelSpy::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            empty_rec.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "reattach recovery must succeed");
                            return Ok(());
                        };
                        prop_assert_eq!(reattached.worker().bare_cancels.as_slice(), &[j1]);
                        prop_assert!(reattached.worker().tokens.is_empty());
                    }
                }

                #[test]
                fn rejects_any_distinct_hash_colliding_context_delta_on_recovery(
                    val_a in any::<u32>(),
                    val_b in any::<u32>(),
                ) {
                    prop_assume!(val_a != val_b);
                    if let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let rep_a = WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec![PropCollidingItem(val_a)],
                            expansion: None,
                        };
                        let rep_b = WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec![PropCollidingItem(val_b)],
                            expansion: None,
                        };
                        prop_assert_eq!(
                            super::super::super::compute_worker_report_digest(&rep_a),
                            super::super::super::compute_worker_report_digest(&rep_b)
                        );

                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            PropCollidingWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<PropCollidingItem>::new(),
                        );
                        prop_assert!(
                            coord
                                .start_session(
                                    SessionId::const_new::<1>(),
                                    wf,
                                    Context::empty(),
                                    tag
                                )
                                .is_ok()
                        );
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        coord.worker_mut().reports.push_back(rep_a.clone());
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                        let mut w_other = coord.worker().clone();
                        w_other.unacked = Some(rep_b);
                        let Ok(mut rec_other) = Coordinator::try_recover_with_context_sink(
                            coord.store().clone(),
                            InMemoryPatternCatalog::new(),
                            w_other,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "recovery must succeed");
                            return Ok(());
                        };
                        prop_assert!(rec_other.worker().unacknowledged_report().is_some());
                        prop_assert_eq!(
                            rec_other.tick().map(|o| o.kind()),
                            Ok(TickKind::ReportRefused)
                        );

                        let mut w_same = coord.worker().clone();
                        w_same.unacked = Some(rep_a);
                        let Ok(rec_same) = Coordinator::try_recover_with_context_sink(
                            coord.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            w_same,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "recovery must succeed");
                            return Ok(());
                        };
                        prop_assert_eq!(rec_same.worker().unacknowledged_report(), None);
                    }
                }

                #[test]
                fn persisted_cursor_advances_past_arbitrary_refused_ordered_reports(
                    extra_refusals in 1usize..=5,
                ) {
                    if let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) {
                        let j1 = JobId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            crate::OrderedWorkerPort::new(PropDurableWorker::default()),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::new(),
                        );
                        prop_assert!(
                            coord
                                .start_session(
                                    SessionId::const_new::<87>(),
                                    wf,
                                    Context::empty(),
                                    tag
                                )
                                .is_ok()
                        );
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(
                            coord.worker_mut().enqueue_sequenced_report(
                                crate::SequencedWorkerReport {
                                    seq: crate::JobReportSeq::INITIAL,
                                    report: WorkerReport::Started { job: j1 },
                                }
                            ),
                            Ok(())
                        );
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        for i in 0..extra_refusals {
                            if let Ok(seq) = crate::JobReportSeq::try_new(i as u64 + 2) {
                                prop_assert_eq!(
                                    coord.worker_mut().enqueue_sequenced_report(
                                        crate::SequencedWorkerReport {
                                            seq,
                                            report: WorkerReport::Started { job: j1 },
                                        }
                                    ),
                                    Ok(())
                                );
                                prop_assert_eq!(
                                    coord.tick().map(|o| o.kind()),
                                    Ok(TickKind::ReportRefused)
                                );
                            }
                        }

                        let Ok(mut rec) = Coordinator::try_recover_with_context_sink(
                            coord.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            crate::OrderedWorkerPort::new(PropDurableWorker::default()),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        ) else {
                            prop_assert!(false, "recovery must succeed");
                            return Ok(());
                        };
                        let expected_next =
                            crate::JobReportSeq::try_new(extra_refusals as u64 + 2).ok();
                        prop_assert_eq!(rec.worker().orderer().next_expected_seq(j1), expected_next);
                        if let Some(next_seq) = expected_next {
                            prop_assert_eq!(
                                rec.worker_mut().enqueue_sequenced_report(
                                    crate::SequencedWorkerReport {
                                        seq: next_seq,
                                        report: WorkerReport::Succeeded {
                                            job: j1,
                                            outcome: tag,
                                            context_delta: vec![1u16],
                                            expansion: None,
                                        },
                                    }
                                ),
                                Ok(())
                            );
                            prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                            prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                        }
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        mod try_recover_with_durable_contexts {
            use std::path::PathBuf;
            use std::sync::atomic::{AtomicU64, Ordering};

            use super::*;

            static PROP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

            struct PropScopedDir(PathBuf);

            impl PropScopedDir {
                fn new(label: &str) -> Option<Self> {
                    let id = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                    let path = std::env::temp_dir().join(format!(
                        "symbiote-coord-prop-durable-{label}-{}-{id}",
                        std::process::id()
                    ));
                    drop(std::fs::remove_dir_all(&path));
                    std::fs::create_dir_all(&path).ok()?;
                    Some(Self(path))
                }
            }

            impl Drop for PropScopedDir {
                fn drop(&mut self) {
                    drop(std::fs::remove_dir_all(&self.0));
                }
            }

            fn start_prop_durable(
                dir: &PropScopedDir,
                session: SessionId,
                item: u16,
            ) -> Option<(crate::SessionBinding, PropDurableWorker)> {
                let pers = crate::SessionPersistence::open(&dir.0).ok()?;
                let ev_store = pers.open_event_log().ok()?;
                let durable_ctx = pers.open_durable_context_store::<u16>().ok()?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::with_durable_contexts(
                    ev_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    PropDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    durable_ctx,
                );
                let init = Context::try_new(vec![item]).ok()?;
                drop(coord.start_session(session, wf, init, tag).ok()?);
                let binding = coord.session_binding()?;
                let worker = coord.worker().clone();
                Some((binding, worker))
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn recovers_any_session_and_returns_foreign_worker_on_mismatch(
                    id_a_raw in 1u64..=500,
                    id_b_raw in 501u64..=1_000,
                    item_a in any::<u16>(),
                    item_b in any::<u16>(),
                ) {
                    if let (Ok(id_a), Ok(id_b), Some(dir_a), Some(dir_b)) = (
                        SessionId::try_new(id_a_raw),
                        SessionId::try_new(id_b_raw),
                        PropScopedDir::new("a"),
                        PropScopedDir::new("b"),
                    ) {
                        let Some((binding_a, worker_a)) =
                            start_prop_durable(&dir_a, id_a, item_a)
                        else {
                            prop_assert!(false, "start_prop_durable a failed");
                            return Ok(());
                        };
                        let Some((binding_b, _worker_b)) =
                            start_prop_durable(&dir_b, id_b, item_b)
                        else {
                            prop_assert!(false, "start_prop_durable b failed");
                            return Ok(());
                        };

                        let Ok(pers_b) = crate::SessionPersistence::open(&dir_b.0) else {
                            prop_assert!(false, "open pers_b failed");
                            return Ok(());
                        };
                        let (Ok(ev_b), Ok(ctx_b)) = (
                            pers_b.open_event_log(),
                            pers_b.open_durable_context_store::<u16>(),
                        ) else {
                            prop_assert!(false, "reopen b failed");
                            return Ok(());
                        };
                        let mismatch = Coordinator::try_recover_with_durable_contexts(
                            ev_b,
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            worker_a,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ctx_b,
                        );
                        let Err((returned_worker, err)) = mismatch else {
                            prop_assert!(false, "foreign worker must fail closed");
                            return Ok(());
                        };
                        prop_assert_eq!(
                            err,
                            RuntimeError::WorkerSessionMismatch {
                                expected: Some(binding_b),
                                actual: binding_a,
                            }
                        );
                        prop_assert_eq!(returned_worker.session_binding(), Some(binding_a));

                        let Ok(pers_a) = crate::SessionPersistence::open(&dir_a.0) else {
                            prop_assert!(false, "open pers_a failed");
                            return Ok(());
                        };
                        let (Ok(ev_a), Ok(ctx_a)) = (
                            pers_a.open_event_log(),
                            pers_a.open_durable_context_store::<u16>(),
                        ) else {
                            prop_assert!(false, "reopen a failed");
                            return Ok(());
                        };
                        let recovered = Coordinator::try_recover_with_durable_contexts(
                            ev_a,
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            returned_worker,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ctx_a,
                        );
                        prop_assert!(recovered.is_ok());
                        if let Ok(rec) = recovered {
                            prop_assert_eq!(rec.view().session_id(), Some(id_a));
                            prop_assert_eq!(rec.session_binding(), Some(binding_a));
                        }
                    }
                }
            }
        }

        mod verify_worker_binding {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn agrees_with_recover_for_any_persisted_run_salt(
                    salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                    salt_b_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    prop_assume!(salt_a_raw != salt_b_raw);
                    if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                        core::num::NonZeroU64::new(salt_a_raw),
                        core::num::NonZeroU64::new(salt_b_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) && let (Ok(salt_a), Ok(salt_b)) = (
                        crate::domain::SessionRunSalt::try_new(nz_a),
                        crate::domain::SessionRunSalt::try_new(nz_b),
                    ) {
                        type PropCoord = Coordinator<
                            u16,
                            InMemoryEventLogStore,
                            InMemoryPatternCatalog<CapabilityId, GuardTag>,
                            PropDurableWorker,
                            DeterministicEnv,
                        >;
                        let sid = SessionId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let Ok(mut a) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_a) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(a.start_session(sid, wf.clone(), Context::empty(), tag).is_ok());

                        let Ok(mut b) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_b) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(b.start_session(sid, wf, Context::empty(), tag).is_ok());

                        let expected_a = a.session_binding();
                        let expected_b = b.session_binding();
                        let verify_match =
                            PropCoord::verify_worker_binding(a.store(), a.contexts(), a.worker());
                        let rec_match = Coordinator::recover(
                            a.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            a.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            a.contexts().clone(),
                        );
                        let try_rec_match = Coordinator::try_recover_with_context_sink(
                            a.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            a.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            a.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        );
                        prop_assert_eq!(verify_match, Ok(expected_a));
                        prop_assert_eq!(rec_match.ok().and_then(|c| c.session_binding()), expected_a);
                        prop_assert_eq!(
                            try_rec_match.ok().and_then(|c| c.session_binding()),
                            expected_a
                        );

                        let expected_mismatch = expected_a.map(|actual| {
                            RuntimeError::WorkerSessionMismatch { expected: expected_b, actual }
                        });
                        let verify_mismatch =
                            PropCoord::verify_worker_binding(b.store(), b.contexts(), a.worker());
                        let rec_mismatch = Coordinator::recover(
                            b.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            a.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                        );
                        let try_rec_mismatch = Coordinator::try_recover_with_context_sink(
                            b.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            a.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            b.contexts().clone(),
                            crate::event_store::NoopContextSink,
                        );
                        prop_assert_eq!(verify_mismatch.err(), expected_mismatch.clone());
                        prop_assert_eq!(rec_mismatch.err(), expected_mismatch.clone());
                        prop_assert_eq!(
                            try_rec_mismatch.err().map(|(_w, e)| e),
                            expected_mismatch
                        );
                    }
                }
            }
        }

        mod try_with_run_salt {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn returns_coordinator_intact_on_post_start_rejection_for_any_salt_pair(
                    salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                    salt_b_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                        core::num::NonZeroU64::new(salt_a_raw),
                        core::num::NonZeroU64::new(salt_b_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) && let (Ok(salt_a), Ok(salt_b)) = (
                        crate::domain::SessionRunSalt::try_new(nz_a),
                        crate::domain::SessionRunSalt::try_new(nz_b),
                    ) {
                        let Ok(mut coord) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .try_with_run_salt(salt_a) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert_eq!(coord.run_salt(), Some(salt_a));
                        prop_assert!(coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .is_ok());
                        let binding_before = coord.session_binding();
                        let Err((returned, err)) = coord.try_with_run_salt(salt_b) else {
                            prop_assert!(false, "post-start try_with_run_salt must fail");
                            return Ok(());
                        };
                        prop_assert_eq!(
                            err,
                            RuntimeError::Kernel(
                                symbiote_kernel::KernelError::SessionAlreadyStarted
                            )
                        );
                        prop_assert_eq!(returned.run_salt(), Some(salt_a));
                        prop_assert_eq!(returned.session_binding(), binding_before);
                    }
                }
            }
        }

        mod with_run_salt {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn rejects_post_start_salt_change_for_any_salt_pair(
                    salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                    salt_b_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                        core::num::NonZeroU64::new(salt_a_raw),
                        core::num::NonZeroU64::new(salt_b_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) && let (Ok(salt_a), Ok(salt_b)) = (
                        crate::domain::SessionRunSalt::try_new(nz_a),
                        crate::domain::SessionRunSalt::try_new(nz_b),
                    ) {
                        let Ok(mut coord) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt_a) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert_eq!(coord.run_salt(), Some(salt_a));
                        prop_assert!(coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .is_ok());
                        prop_assert_eq!(
                            coord.with_run_salt(salt_b).err(),
                            Some(RuntimeError::Kernel(
                                symbiote_kernel::KernelError::SessionAlreadyStarted,
                            ))
                        );
                    }
                }
            }
        }

        mod run_salt {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn round_trips_persisted_salt_through_recovery(
                    salt_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    if let (Some(nz), Ok(wf)) = (
                        core::num::NonZeroU64::new(salt_raw),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) && let Ok(salt) = crate::domain::SessionRunSalt::try_new(nz)
                    {
                        let Ok(mut coord) = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        )
                        .with_run_salt(salt) else {
                            prop_assert!(false, "fresh coordinator must accept run salt");
                            return Ok(());
                        };
                        prop_assert!(coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .is_ok());
                        let recovered = Coordinator::recover(
                            coord.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            coord.worker().clone(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            coord.contexts().clone(),
                        );
                        prop_assert_eq!(recovered.ok().and_then(|c| c.run_salt()), Some(salt));
                    }
                }
            }
        }

        mod resolve_in_doubt_cancelled {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn resolves_any_crashed_cancel_request_with_fresh_worker_and_replay_parity(
                    cap_raw in 1u16..=64,
                    mark_running in any::<bool>(),
                ) {
                    if let Ok(cap) = CapabilityId::try_new(cap_raw)
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut before = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(before
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                tag,
                            )
                            .is_ok());
                        prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        if mark_running {
                            before.worker_mut().reports.clear();
                            before
                                .worker_mut()
                                .reports
                                .push_back(WorkerReport::Started { job: j1 });
                            prop_assert_eq!(
                                before.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        prop_assert!(before.request_cancel(j1).is_ok());

                        // Crash before CancelAcknowledged and recover with a fresh unowning worker.
                        let Ok(mut after) = Coordinator::recover(
                            before.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            before.contexts().clone(),
                        ) else {
                            prop_assert!(false, "fresh worker recovery must succeed");
                            return Ok(());
                        };
                        prop_assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(
                            after.view().job(j1).map(|r| (r.phase, r.cancel_requested)),
                            Some((JobPhase::InDoubt, true))
                        );
                        let res = after.resolve_in_doubt_cancelled(j1);
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(
                            after.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Cancelled)
                        );
                        prop_assert_eq!(after.view().admission_count(), 0);
                        prop_assert!(after.view().is_all_scopes_drained());
                        prop_assert_eq!(
                            symbiote_kernel::ExecutionState::replay(after.store().accepted())
                                .map(|st| st.view().event_log().accepted().to_vec()),
                            Ok(after.view().event_log().accepted().to_vec())
                        );
                    }
                }
            }
        }

        mod start_session {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn rejects_any_non_empty_store_even_after_unstarted_refusal(
                    cap_raw in 1u16..=16,
                    session_raw in 1u64..=16,
                    rejected_seq in 1u64..=8,
                    use_rejected_only in any::<bool>(),
                ) {
                    let Ok(cap) = CapabilityId::try_new(cap_raw) else {
                        return Err(TestCaseError::fail("invalid CapabilityId"));
                    };
                    let Ok(session_id) = SessionId::try_new(session_raw) else {
                        return Err(TestCaseError::fail("invalid SessionId"));
                    };
                    let Ok(wf) = sequence(vec![cap]) else {
                        return Err(TestCaseError::fail("invalid sequence workflow"));
                    };
                    let Ok(rej_id) = EventId::try_new(1, rejected_seq) else {
                        return Err(TestCaseError::fail("invalid rejected EventId"));
                    };

                    let tag = GuardTag::const_new::<1>();
                    let store = if use_rejected_only {
                        let mut s = InMemoryEventLogStore::new();
                        prop_assert_eq!(s.persist_rejected(rej_id, "prior"), Ok(()));
                        s
                    } else {
                        let mut seed = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            AutoWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(
                            seed.start_session(session_id, wf.clone(), Context::empty(), tag)
                                .is_ok()
                        );
                        seed.store().clone()
                    };

                    let mut fresh_env = DeterministicEnv::new();
                    fresh_env.set_producer_next_seq(
                        super::super::super::COORDINATOR_PRODUCER,
                        symbiote_event_log::LocalSeq::const_new::<100>(),
                    );
                    let Ok(expected_cancel_id) = EventId::try_new(1, 100) else {
                        return Err(TestCaseError::fail("invalid cancel EventId"));
                    };
                    let mut fresh = Coordinator::new(
                        store,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        AutoWorker::default(),
                        fresh_env,
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    let cancel_refused = matches!(
                        fresh.request_cancel(JobId::const_new::<99>()),
                        Err(RuntimeError::Refused { id, .. }) if id == expected_cancel_id
                    );
                    prop_assert!(cancel_refused);
                    prop_assert_eq!(
                        fresh.start_session(session_id, wf, Context::empty(), tag),
                        Err(RuntimeError::StoreNotEmpty)
                    );
                }

                #[test]
                fn dirty_unbound_ordered_worker_fails_preflight_without_persisting_history(
                    raw_sid in 1u64..=1_000,
                    raw_job in 1u64..=1_000,
                    raw_seq in 1u64..=16,
                ) {
                    let Ok(session_id) = SessionId::try_new(raw_sid) else {
                        return Err(TestCaseError::fail("invalid SessionId"));
                    };
                    let Ok(job) = JobId::try_new(raw_job) else {
                        return Err(TestCaseError::fail("invalid JobId"));
                    };
                    let Ok(seq) = crate::JobReportSeq::try_new(raw_seq) else {
                        return Err(TestCaseError::fail("invalid JobReportSeq"));
                    };
                    let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                        return Err(TestCaseError::fail("invalid workflow"));
                    };
                    let Ok(seed) = Context::try_new(vec![1u16]) else {
                        return Err(TestCaseError::fail("invalid context"));
                    };
                    let tag = GuardTag::const_new::<1>();
                    let mut worker = crate::OrderedWorkerPort::new(PropDurableWorker::default());
                    worker.restore_job_seq(job, seq);
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert_eq!(
                        coord.start_session(session_id, wf, seed, tag),
                        Err(RuntimeError::DirtyUnboundWorker { expected: None })
                    );
                    prop_assert!(coord.store().is_empty());
                    prop_assert_eq!(coord.contexts().len(), 0);
                }
            }
        }

        mod tick {
            use super::*;

            struct PropFallbackStore {
                inner: InMemoryEventLogStore,
                transient_failures_left: u8,
            }

            impl EventLogStore for PropFallbackStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    self.inner.load_snapshot()
                }

                fn persist_accepted(
                    &mut self,
                    event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    if matches!(event.payload(), Fact::JobSucceeded { .. }) {
                        return Err(StoreError::RecordTooLarge {
                            actual: 5_000_000,
                            limit: 4_194_304,
                        });
                    }
                    if self.transient_failures_left > 0
                        && matches!(event.payload(), Fact::JobFailed { .. })
                    {
                        self.transient_failures_left -= 1;
                        return Err(StoreError::Backend("transient io on fallback".to_owned()));
                    }
                    self.inner.persist_accepted(event)
                }

                fn persist_rejected(
                    &mut self,
                    id: EventId,
                    reason: &str,
                ) -> Result<(), StoreError> {
                    self.inner.persist_rejected(id, reason)
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(16))]

                #[test]
                fn transient_fallback_retries_preserve_uncommitted_worker_event_id(
                    cap_raw in 1u16..=16,
                    transient_failures in 0u8..=3,
                    pin_near_max_seq in any::<bool>(),
                ) {
                    let Ok(cap) = CapabilityId::try_new(cap_raw) else {
                        return Err(TestCaseError::fail("invalid CapabilityId"));
                    };
                    let Ok(wf) = sequence(vec![cap]) else {
                        return Err(TestCaseError::fail("invalid sequence workflow"));
                    };
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut env = DeterministicEnv::new();
                    let expected_fallback_seq = if pin_near_max_seq {
                        env.set_producer_next_seq(
                            super::super::super::WORKER_PRODUCER,
                            symbiote_event_log::LocalSeq::const_new::<
                                9_223_372_036_854_775_806,
                            >(),
                        );
                        9_223_372_036_854_775_807
                    } else {
                        2
                    };
                    let mut coord = Coordinator::new(
                        PropFallbackStore {
                            inner: InMemoryEventLogStore::new(),
                            transient_failures_left: transient_failures,
                        },
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        env,
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .is_ok()
                    );
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    for _ in 0..transient_failures {
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                        prop_assert_eq!(
                            coord.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Running)
                        );
                    }
                    let Ok(TickOutcome::Progressed(acc)) = coord.tick() else {
                        return Err(TestCaseError::fail(
                            "expected TickOutcome::Progressed with fallback JobFailed",
                        ));
                    };
                    prop_assert_eq!(
                        EventId::try_new(2, expected_fallback_seq).ok(),
                        Some(acc.id())
                    );
                    let is_val_rejected = matches!(
                        acc.payload(),
                        Fact::JobFailed {
                            job,
                            reason: FailureKind::ValidationRejected,
                            ..
                        } if *job == j1
                    );
                    prop_assert!(is_val_rejected);
                    prop_assert_eq!(coord.view().admission_count(), 0);
                    prop_assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                }

                #[test]
                fn retires_any_oversized_worker_report_bytes_without_stranding_pending_report(
                    extra_bytes in 1usize..=65_536,
                ) {
                    use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                    use crate::coordinator::tests::coordinator::tick::{
                        SizedBytesItem, SizedBytesWorker, build_side_sibling_workflow,
                    };

                    let wf = build_side_sibling_workflow();
                    let seed = Context::try_new(vec![SizedBytesItem {
                        tag: 1,
                        bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
                    }])
                    .ok();
                    prop_assert!(wf.is_some() && seed.is_some());
                    if let (Some(wf), Some(seed)) = (wf, seed) {
                        let tag = GuardTag::const_new::<1>();
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            SizedBytesWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                            ContextStore::<SizedBytesItem>::new(),
                        );
                        prop_assert!(
                            coord
                                .start_session(SessionId::const_new::<130>(), wf, seed, tag)
                                .is_ok()
                        );
                        let j1 = JobId::const_new::<1>();
                        for _ in 0..2 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: Vec::new(),
                            expansion: None,
                        });
                        for _ in 0..6 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        let side_job = coord
                            .worker()
                            .dispatched
                            .iter()
                            .find(|d| d.input.capability().as_u16() == 2)
                            .map(|d| d.job_id);
                        let main_job = coord
                            .worker()
                            .dispatched
                            .iter()
                            .find(|d| d.input.capability().as_u16() == 3)
                            .map(|d| d.job_id);
                        if let (Some(side_job), Some(main_job)) = (side_job, main_job) {
                            coord
                                .worker_mut()
                                .reports
                                .push_back(WorkerReport::Started { job: side_job });
                            coord
                                .worker_mut()
                                .reports
                                .push_back(WorkerReport::Started { job: main_job });
                            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                job: side_job,
                                outcome: tag,
                                context_delta: vec![SizedBytesItem {
                                    tag: 2,
                                    bytes: (MAX_CONTEXT_TOTAL_BYTES / 2) + extra_bytes,
                                }],
                                expansion: None,
                            });
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                            let retired = coord.tick();
                            let is_validation_rejected = matches!(
                                retired,
                                Ok(TickOutcome::Progressed(ref acc))
                                    if matches!(
                                        acc.payload(),
                                        Fact::JobFailed {
                                            job,
                                            reason: FailureKind::ValidationRejected,
                                            ..
                                        } if *job == side_job
                                    )
                            );
                            prop_assert!(is_validation_rejected);
                            prop_assert!(coord.pending_report.is_none());
                            prop_assert!(coord.request_cancel(main_job).is_ok());
                        }
                    }
                }

                #[test]
                fn retires_any_oversized_atomic_fan_in_bytes_before_dispatch(
                    extra_bytes in 1usize..=65_536,
                ) {
                    use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                    use crate::coordinator::tests::coordinator::tick::{
                        SizedBytesItem, SizedBytesWorker,
                        build_side_atomic_fan_in_with_main_workflow,
                    };

                    let wf = build_side_atomic_fan_in_with_main_workflow();
                    prop_assert!(wf.is_some());
                    if let Some(wf) = wf {
                        let tag = GuardTag::const_new::<1>();
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            SizedBytesWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                            ContextStore::<SizedBytesItem>::new(),
                        );
                        prop_assert!(
                            coord
                                .start_session(
                                    SessionId::const_new::<131>(),
                                    wf,
                                    Context::empty(),
                                    tag,
                                )
                                .is_ok()
                        );
                        let mut join_rejected = false;
                        let mut completed = false;
                        for _ in 0..48 {
                            match coord.tick() {
                                Ok(TickOutcome::Progressed(acc)) => match acc.payload() {
                                    Fact::JobSubmitted { job, .. } => {
                                        let cap = coord
                                            .view()
                                            .job(*job)
                                            .map_or(0, |r| r.capability.as_u16());
                                        let delta = match cap {
                                            2 => vec![SizedBytesItem {
                                                tag: 2,
                                                bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
                                            }],
                                            3 => vec![SizedBytesItem {
                                                tag: 3,
                                                bytes: (MAX_CONTEXT_TOTAL_BYTES / 2) + extra_bytes,
                                            }],
                                            _ => vec![SizedBytesItem {
                                                tag: u32::from(cap),
                                                bytes: 8,
                                            }],
                                        };
                                        coord
                                            .worker_mut()
                                            .reports
                                            .push_back(WorkerReport::Started { job: *job });
                                        coord.worker_mut().reports.push_back(
                                            WorkerReport::Succeeded {
                                                job: *job,
                                                outcome: tag,
                                                context_delta: delta,
                                                expansion: None,
                                            },
                                        );
                                    }
                                    Fact::JobFailed {
                                        job,
                                        reason: FailureKind::ValidationRejected,
                                        ..
                                    } if coord
                                        .view()
                                        .job(*job)
                                        .is_some_and(|r| r.capability.as_u16() == 4) =>
                                    {
                                        join_rejected = true;
                                    }
                                    _ => {}
                                },
                                Ok(TickOutcome::Completed(_)) => {
                                    completed = true;
                                    break;
                                }
                                Ok(_) => {}
                                Err(err) => prop_assert!(false, "unexpected tick error: {err:?}"),
                            }
                        }
                        prop_assert!(join_rejected);
                        prop_assert!(completed);
                        prop_assert!(
                            coord
                                .worker()
                                .dispatched
                                .iter()
                                .all(|d| d.input.capability().as_u16() != 4)
                        );
                    }
                }

                #[test]
                fn drop_budget_exhaustion_reports_completed_for_any_completed_split_session(
                    raw_sid in 1u64..=1_000,
                    extra_flood in 0usize..=8,
                ) {
                    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;
                    use crate::coordinator::tests::coordinator::tick::make_flood_split_wf;

                    let Ok(session_id) = SessionId::try_new(raw_sid) else {
                        return Err(TestCaseError::fail("invalid SessionId"));
                    };
                    let Some(wf) = make_flood_split_wf() else {
                        return Err(TestCaseError::fail("invalid split workflow"));
                    };
                    let tag = GuardTag::const_new::<1>();
                    let j3 = JobId::const_new::<3>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(session_id, wf, Context::empty(), tag).is_ok());
                    // j1: create, submit (auto-enqueues Started+Succeeded), Started, Succeeded.
                    for _ in 0..4 {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    // Create j2 & j3, submit j2 (auto-enqueues Started+Succeeded), Started+Succeeded j2, submit j3.
                    for _ in 0..6 {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    // Replace j3's auto-queued Succeeded with Failed(TimedOut) + capped late notifications.
                    coord.worker_mut().reports.clear();
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j3,
                        reason: FailureKind::TimedOut,
                    });
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("cap-{idx}"),
                        });
                    }
                    for _ in 0..(2 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    prop_assert!(coord.view().is_root_exited());
                    prop_assert!(coord.view().is_all_scopes_drained());
                    for idx in 0..(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + extra_flood) {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("flood-{idx}"),
                        });
                    }
                    prop_assert_eq!(
                        coord.tick(),
                        Ok(TickOutcome::Completed(coord.view().root_exit_tokens()))
                    );
                }

                #[test]
                fn finished_session_multi_tick_flood_never_emits_idle(
                    raw_sid in 1u64..=1_000,
                    extra_flood in 1usize..=64,
                    use_drain_only in any::<bool>(),
                ) {
                    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;
                    use crate::coordinator::tests::coordinator::tick::make_flood_split_wf;

                    let Ok(session_id) = SessionId::try_new(raw_sid) else {
                        return Err(TestCaseError::fail("invalid SessionId"));
                    };
                    let Some(wf) = make_flood_split_wf() else {
                        return Err(TestCaseError::fail("invalid split workflow"));
                    };
                    let tag = GuardTag::const_new::<1>();
                    let j3 = JobId::const_new::<3>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(session_id, wf, Context::empty(), tag).is_ok());
                    for _ in 0..10 {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    coord.worker_mut().reports.clear();
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j3,
                        reason: FailureKind::TimedOut,
                    });
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("cap-{idx}"),
                        });
                    }
                    for _ in 0..(2 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    prop_assert!(coord.view().is_root_exited());
                    prop_assert!(coord.view().is_all_scopes_drained());

                    let expected_tokens = coord.view().root_exit_tokens();
                    let flood_count =
                        2 * MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + extra_flood;
                    for idx in 0..flood_count {
                        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                            job: j3,
                            detail: format!("flood-{idx}"),
                        });
                    }
                    let mut idle_count = 0usize;
                    let mut ticks = 0usize;
                    while !coord.worker().reports.is_empty() {
                        let outcome = if use_drain_only {
                            coord.tick_drain_only()
                        } else {
                            coord.tick()
                        };
                        ticks += 1;
                        if outcome == Ok(TickOutcome::Idle) {
                            idle_count += 1;
                        }
                        prop_assert_eq!(outcome, Ok(TickOutcome::Completed(expected_tokens.clone())));
                    }
                    prop_assert_eq!(idle_count, 0);
                    prop_assert_eq!(ticks, 3);
                }

                #[test]
                fn buffered_cancel_ack_after_worker_swap_always_reconciles_to_cancelled(
                    raw_sid in 1u64..=1_000,
                    cap_raw in 1u16..=64,
                ) {
                    if let (Ok(sid), Ok(cap)) =
                        (SessionId::try_new(raw_sid), CapabilityId::try_new(cap_raw))
                        && let Ok(wf) = sequence(vec![cap])
                    {
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut coord = Coordinator::new(
                            TransientFaultStore::default(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                        for _ in 0..3 {
                            prop_assert_eq!(
                                coord.tick().map(|o| o.kind()),
                                Ok(TickKind::Progressed)
                            );
                        }
                        prop_assert!(coord.request_cancel(j1).is_ok());
                        coord.worker_mut().reports.clear();
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                        coord.store_mut().fail_next = true;
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

                        let Some(binding) = coord.session_binding() else {
                            prop_assert!(false, "expected session binding");
                            return Ok(());
                        };
                        let mut empty = PropDurableWorker::default();
                        prop_assert_eq!(empty.bind_session(binding), Ok(()));
                        *coord.worker_mut() = empty;

                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            coord.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::CancelObserved)
                        );
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            coord.view().job(j1).map(|r| r.phase),
                            Some(JobPhase::Cancelled)
                        );
                        prop_assert_eq!(coord.view().admission_count(), 0);
                    }
                }
            }
        }

        mod tick_drain_only {
            use super::*;

            proptest! {
                #[test]
                fn never_submits_created_jobs_and_propagates_store_errors(
                    sid in 1u64..1000,
                    fail_store in any::<bool>(),
                ) {
                    if let (Ok(session), Ok(wf)) = (
                        SessionId::try_new(sid),
                        sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]),
                    ) {
                        let mut coord = Coordinator::new(
                            TransientFaultStore::default(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(
                            coord
                                .start_session(session, wf, Context::empty(), GuardTag::const_new::<1>())
                                .is_ok()
                        );
                        if fail_store {
                            coord.store_mut().fail_next = true;
                            prop_assert!(matches!(coord.tick_drain_only(), Err(RuntimeError::Store(_))));
                        } else {
                            // Materializes Job 1 as Created, then never submits it.
                            prop_assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                            prop_assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Blocked));
                            prop_assert_eq!(coord.view().admission_count(), 0);
                            prop_assert_eq!(coord.view().created_jobs().len(), 1);
                        }
                    }
                }
            }
        }

        mod tick_with_mode {
            use super::*;

            proptest! {
                #[test]
                fn submits_only_in_normal_mode(
                    sid in 1u64..1000,
                    normal in any::<bool>(),
                ) {
                    if let (Ok(session), Ok(wf)) = (
                        SessionId::try_new(sid),
                        sequence(vec![CapabilityId::const_new::<1>()]),
                    ) {
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            PropDurableWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::<u16>::new(),
                        );
                        prop_assert!(
                            coord
                                .start_session(session, wf, Context::empty(), GuardTag::const_new::<1>())
                                .is_ok()
                        );
                        // Materialize Job 1 first.
                        prop_assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                        let mode = if normal { TickMode::Normal } else { TickMode::DrainOnly };
                        let outcome = coord.tick_with_mode(mode);
                        if normal {
                            prop_assert_eq!(outcome.map(|o| o.kind()), Ok(TickKind::Progressed));
                            prop_assert_eq!(coord.view().admission_count(), 1);
                        } else {
                            prop_assert_eq!(outcome.map(|o| o.kind()), Ok(TickKind::Blocked));
                            prop_assert_eq!(coord.view().admission_count(), 0);
                        }
                    }
                }
            }
        }
    }
}
