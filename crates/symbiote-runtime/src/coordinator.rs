//! Steppable `Runtime` `Coordinator` wiring kernel, scheduler, and injectable effect ports.

mod commands;
mod digest;
mod errors;
mod ownership_witness;
mod persisted;
mod reconcile;
mod report_translate;
mod tick;

use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::PatternCatalog;
#[cfg(doc)]
use symbiote_context::Context;
use symbiote_context::{ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::EventId;
#[cfg(doc)]
use symbiote_kernel::Fact;
use symbiote_kernel::{CapabilityId, EpochMillis, ExecutionView, JobId, KernelError, SessionId};
use symbiote_petri::GuardTag;
use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

pub use symbiote_kernel::{
    CoordinatorSteeringState, MAX_PENDING_STEERING_GUIDANCE, MAX_STEERING_GUIDANCE_BYTES,
    SteeringGuidance,
};

pub use self::digest::CanonicalDigestEncoder;
pub use self::errors::{
    COORDINATOR_PRODUCER, MAX_CANCEL_TERMINAL_WAIT_MILLIS,
    MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK, MAX_LATE_NOTIFICATION_DETAIL_BYTES,
    ReportDropCause, ReportRefusalReason, RuntimeError, SteeringError, TickOutcome,
    WORKER_PRODUCER,
};
pub(crate) use self::reconcile::fact_worker_report_job;

#[cfg(test)]
use self::digest::compute_worker_report_digest;
use self::digest::{
    check_worker_binding_compatible, derive_session_identity, verify_or_bind_worker,
    verify_recovered_contexts_against_sink,
};
use self::persisted::PersistedState;
use self::reconcile::{
    UnackedReconcileOutcome, collect_recovered_active_jobs, init_cancel_terminal_deadlines,
    max_stored_refusals, queue_held_report, reconcile_persisted_unacknowledged_report,
    redeliver_outstanding_cancels, restore_worker_report_cursors,
};
#[cfg(test)]
use self::reconcile::{
    collect_outstanding_cancel_jobs, collect_retired_jobs, is_capped_retry_evidence,
    is_unacknowledged_report_already_persisted, next_phase_for_job_fact,
};
#[cfg(test)]
use self::report_translate::translate_worker_report;
#[cfg(doc)]
use crate::artifact_store::ArtifactStore;
use crate::artifact_store::InMemoryArtifactStore;
#[cfg(doc)]
use crate::domain::SessionOriginDigest;
use crate::domain::{JobReportSeq, SessionBinding, SessionRunSalt};
use crate::env::RuntimeEnv;
use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogStore, NoopContextSink,
};
#[cfg(feature = "serde")]
use crate::file_store::{DurableContextStore, FileContextLog};
use crate::worker::{WorkerPort, WorkerReport};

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

#[cfg(test)]
#[path = "../tests/unit/coordinator.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/coordinator.rs"]
mod proptests;
