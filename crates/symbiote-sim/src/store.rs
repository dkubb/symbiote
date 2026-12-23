//! Deterministic fault-injecting [`EventLogStore`] wrapper for DST store-fault chaos.

use core::hash::Hash;

use symbiote_atlas::PatternCatalog;
use symbiote_context::{Context, ContextItemBytes};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{CapabilityId, Fact, SessionId};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_runtime::{
    ArtifactStore, ContextStoreSink, Coordinator, EventLogSnapshot, EventLogStore,
    InMemoryEventLogStore, RuntimeEnv, RuntimeError, StoreError, StoreFailureClass,
    StoreIoErrorKind, StoreIoOp, TickKind, TickOutcome, WorkerPort,
};
use symbiote_scheduler::{Capacity, Ranker};

use crate::fault::Percent;
use crate::oracle::{
    OracleError, check_last_submission_ranked_prefix, check_step_invariants,
    check_step_invariants_with_contexts, check_store_parity,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::worker::SimWorker;

/// Default upper bound on consecutive transient faults injected before forcing a write through.
const DEFAULT_MAX_CONSECUTIVE_FAULTS: usize = 2;

/// Verify both `check_step_invariants` and `check_store_parity` against `coord`.
pub(crate) fn verify_coord_step_and_parity<Item, S, P, W, E, R, C, A>(
    coord: &Coordinator<Item, S, P, W, E, R, C, A>,
    capacity: Capacity,
) -> Result<(), OracleError>
where
    S: EventLogStore,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    check_step_invariants(&coord.view(), capacity)
        .and_then(|()| check_store_parity(&coord.view(), coord.store()))
}

/// Retry a `Coordinator` write across transient `RuntimeError::Store` faults,
/// enforcing step invariants and store parity both on retry and after success.
pub(crate) fn retry_coord_write<Item, S, P, W, E, R, C, A, T>(
    coord: &mut Coordinator<Item, S, P, W, E, R, C, A>,
    capacity: Capacity,
    op: impl FnMut(&mut Coordinator<Item, S, P, W, E, R, C, A>) -> Result<T, RuntimeError>,
    store_faults_recovered: &mut usize,
) -> Result<T, SimError>
where
    S: EventLogStore,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    retry_store_write(
        coord,
        op,
        |c| verify_coord_step_and_parity(c, capacity),
        store_faults_recovered,
    )
    .and_then(|val| {
        verify_coord_step_and_parity(coord, capacity).map_err(SimError::Oracle).map(|()| val)
    })
}

type RecoverResult<Item, S, P, W, E, R, C, A> =
    Result<Coordinator<Item, S, P, W, E, R, C, A>, RuntimeError>;
type SimCoordResult<Item, S, P, W, E, R, C, A> =
    Result<Coordinator<Item, S, P, W, E, R, C, A>, SimError>;

/// Validate a freshly recovered `Coordinator` against step invariants and store parity.
pub(crate) fn verify_recovered_coord<Item, S, P, W, E, R, C, A>(
    recovered: RecoverResult<Item, S, P, W, E, R, C, A>,
    capacity: Capacity,
) -> SimCoordResult<Item, S, P, W, E, R, C, A>
where
    S: EventLogStore,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    recovered.map_err(SimError::Runtime).and_then(|coord| {
        verify_coord_step_and_parity(&coord, capacity).map_err(SimError::Oracle).map(|()| coord)
    })
}

/// Verify both `check_step_invariants_with_contexts` and `check_store_parity` against `coord`.
pub(crate) fn verify_coord_step_with_contexts_and_parity<Item, S, P, W, E, R, C, A>(
    coord: &Coordinator<Item, S, P, W, E, R, C, A>,
    capacity: Capacity,
) -> Result<(), OracleError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .and_then(|()| check_store_parity(&coord.view(), coord.store()))
}

/// Retry a `Coordinator` write across transient `RuntimeError::Store` faults,
/// enforcing context-aware step invariants and store parity both on retry and after success.
pub(crate) fn retry_coord_write_with_contexts<Item, S, P, W, E, R, C, A, T>(
    coord: &mut Coordinator<Item, S, P, W, E, R, C, A>,
    capacity: Capacity,
    op: impl FnMut(&mut Coordinator<Item, S, P, W, E, R, C, A>) -> Result<T, RuntimeError>,
    store_faults_recovered: &mut usize,
) -> Result<T, SimError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    retry_store_write(
        coord,
        op,
        |c| verify_coord_step_with_contexts_and_parity(c, capacity),
        store_faults_recovered,
    )
    .and_then(|val| {
        verify_coord_step_with_contexts_and_parity(coord, capacity)
            .map_err(SimError::Oracle)
            .map(|()| val)
    })
}

/// Map a [`StoreError`] directly into [`SimError::Runtime`].
pub(crate) const fn store_err_to_sim(err: StoreError) -> SimError {
    SimError::Runtime(RuntimeError::Store(err))
}

/// Fail closed with [`OracleError::StateMismatch`] when `ok` is false.
pub(crate) const fn ensure_oracle(ok: bool, field: &'static str) -> Result<(), SimError> {
    if ok { Ok(()) } else { Err(SimError::Oracle(OracleError::StateMismatch { field })) }
}

/// Fail closed with [`OracleError::StoreSnapshotMismatch`] when `ok` is false.
#[cfg(any(feature = "file-store", test))]
pub(crate) const fn ensure_snapshot_parity(ok: bool, detail: &'static str) -> Result<(), SimError> {
    if ok { Ok(()) } else { Err(SimError::Oracle(OracleError::StoreSnapshotMismatch { detail })) }
}

/// Fail closed with [`SimError::SessionDidNotComplete`] (`Idle`) when `ok` is false.
#[cfg(any(feature = "adapters", test))]
pub(crate) const fn ensure_completed(ok: bool) -> Result<(), SimError> {
    if ok { Ok(()) } else { Err(SimError::SessionDidNotComplete(TickKind::Idle)) }
}

/// Evaluate whether every boolean check in `checks` holds.
pub(crate) fn all_true(checks: &[bool]) -> bool {
    checks.iter().all(|&ok| ok)
}

/// Record the first failed invariant label without introducing short-circuit `?` branches.
pub(crate) fn record_check(failure: &mut Option<&'static str>, ok: bool, field: &'static str) {
    if failure.is_none() {
        *failure = (!ok).then_some(field);
    }
}

/// Finalize an accumulated [`record_check`] failure slot into a `Result`.
pub(crate) const fn finish_oracle(failure: Option<&'static str>) -> Result<(), SimError> {
    match failure {
        None => Ok(()),
        Some(field) => Err(SimError::Oracle(OracleError::StateMismatch { field })),
    }
}

/// Notify `worker` when `fact` is [`Fact::JobRetried`].
pub(crate) fn notify_retried_worker(worker: &mut SimWorker, fact: &Fact) {
    if let Fact::JobRetried { superseded, .. } = fact {
        worker.notify_job_retried(*superseded);
    }
}

/// Load an `EventLogSnapshot`, mapping backend failures into `SimError::Runtime`.
pub(crate) fn load_snapshot_for_sim(
    store: &impl EventLogStore,
) -> Result<EventLogSnapshot, SimError> {
    store.load_snapshot().map_err(store_err_to_sim)
}

/// Advance `worker` delivery when work is pending, or fail closed with `SessionDidNotComplete`.
pub(crate) fn step_sim_worker_or_halt(
    worker: &mut SimWorker,
    kind: TickKind,
) -> Result<(), SimError> {
    if !worker.has_pending_work() {
        return Err(SimError::SessionDidNotComplete(kind));
    }
    let _ = worker.step_delivery();
    Ok(())
}

/// Retry a `Coordinator` write operation across transient `RuntimeError::Store`
/// faults, running `verify` on every failed attempt to enforce store parity.
pub(crate) fn retry_store_write<C, T>(
    coord: &mut C,
    mut op: impl FnMut(&mut C) -> Result<T, RuntimeError>,
    mut verify: impl FnMut(&C) -> Result<(), OracleError>,
    recovered_counter: &mut usize,
) -> Result<T, SimError> {
    loop {
        match op(coord) {
            Ok(val) => return Ok(val),
            Err(RuntimeError::Store(err)) => match err.failure_class() {
                StoreFailureClass::Transient => {
                    *recovered_counter += 1;
                    verify(coord).map_err(SimError::Oracle)?;
                }
                StoreFailureClass::Permanent => {
                    return Err(SimError::Runtime(RuntimeError::Store(err)));
                }
            },
            Err(err) => return Err(SimError::Runtime(err)),
        }
    }
}

/// Start a `Session` on `coord`, retrying across transient `RuntimeError::Store`
/// faults while enforcing step invariants and store parity on every attempt.
pub(crate) fn start_session_with_retries<Item, P, W, E, R, C, A>(
    coord: &mut Coordinator<Item, FaultyEventLogStore, P, W, E, R, C, A>,
    session: SessionId,
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    initial_context: Context<Item>,
    entry_outcome: GuardTag,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError>
where
    Item: Clone + Eq + core::hash::Hash + symbiote_context::ContextItemBytes,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    if coord.store().fault_pct().is_zero() {
        drop(
            coord
                .start_session(session, workflow, initial_context, entry_outcome)
                .map_err(SimError::Runtime)?,
        );
    } else {
        drop(retry_store_write(
            coord,
            |c| c.start_session(session, workflow.clone(), initial_context.clone(), entry_outcome),
            |c| {
                check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)
                    .and_then(|()| check_store_parity(&c.view(), c.store()))
            },
            store_faults_recovered,
        )?);
    }
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .and_then(|()| check_store_parity(&coord.view(), coord.store()))
        .map_err(SimError::Oracle)
}

/// Step `coord.tick()` once, handling transient `RuntimeError::Store` faults by
/// verifying step invariants and store parity and returning `Ok(None)` so the
/// caller retries the tick without dropping buffered worker reports.
pub(crate) fn step_tick_with_store_parity<Item, S, P, W, E, R, C, A>(
    coord: &mut Coordinator<Item, S, P, W, E, R, C, A>,
    capacity: Capacity,
    ticks: &mut usize,
    store_faults_recovered: &mut usize,
) -> Result<Option<TickOutcome>, SimError>
where
    Item: Clone + Eq + core::hash::Hash + symbiote_context::ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    R: Ranker,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    let result = coord.tick();
    *ticks += 1;
    match result {
        Ok(outcome) => {
            check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                .map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            if let TickOutcome::Progressed(ref accepted) = outcome
                && matches!(accepted.payload(), Fact::JobSubmitted { .. })
            {
                check_last_submission_ranked_prefix(&coord.view(), coord.policy())
                    .map_err(SimError::Oracle)?;
            }
            Ok(Some(outcome))
        }
        Err(RuntimeError::Store(err)) => match err.failure_class() {
            StoreFailureClass::Transient => {
                *store_faults_recovered += 1;
                check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                    .map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                Ok(None)
            }
            StoreFailureClass::Permanent => Err(SimError::Runtime(RuntimeError::Store(err))),
        },
        Err(err) => Err(SimError::Runtime(err)),
    }
}

/// Deterministic fault-injecting [`EventLogStore`] wrapping [`InMemoryEventLogStore`].
///
/// Injects seeded transient [`StoreError::Io`] failures on
/// `persist_accepted`, `persist_rejected`, and `persist_job_report_cursor`
/// without mutating durable state, bounded by `max_consecutive_faults` so
/// retry loops always make finite progress even when `fault_pct` is
/// `Percent::HUNDRED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultyEventLogStore {
    inner: InMemoryEventLogStore,
    rng: SimRng,
    fault_pct: Percent,
    max_consecutive_faults: usize,
    consecutive_faults: usize,
    injected_accepted_faults: usize,
    injected_rejected_faults: usize,
    injected_cursor_faults: usize,
}

impl FaultyEventLogStore {
    /// Construct a fresh [`FaultyEventLogStore`] driven by `seed` and `fault_pct`.
    #[inline]
    #[must_use]
    pub const fn new(seed: SimSeed, fault_pct: Percent) -> Self {
        Self {
            inner: InMemoryEventLogStore::new(),
            rng: SimRng::new(seed),
            fault_pct,
            max_consecutive_faults: DEFAULT_MAX_CONSECUTIVE_FAULTS,
            consecutive_faults: 0,
            injected_accepted_faults: 0,
            injected_rejected_faults: 0,
            injected_cursor_faults: 0,
        }
    }

    /// Override the maximum number of consecutive transient faults injected before allowing a write.
    #[inline]
    #[must_use]
    pub const fn with_max_consecutive_faults(mut self, max_consecutive_faults: usize) -> Self {
        self.max_consecutive_faults = max_consecutive_faults;
        self
    }

    /// Borrow the underlying durable [`InMemoryEventLogStore`].
    #[inline]
    #[must_use]
    pub const fn inner(&self) -> &InMemoryEventLogStore {
        &self.inner
    }

    /// Return the configured transient persistence fault probability.
    #[inline]
    #[must_use]
    pub const fn fault_pct(&self) -> Percent {
        self.fault_pct
    }

    /// Return how many transient faults were injected during `persist_accepted`.
    #[inline]
    #[must_use]
    pub const fn injected_accepted_faults(&self) -> usize {
        self.injected_accepted_faults
    }

    /// Return how many transient faults were injected during `persist_rejected`.
    #[inline]
    #[must_use]
    pub const fn injected_rejected_faults(&self) -> usize {
        self.injected_rejected_faults
    }

    /// Return how many transient faults were injected during standalone `persist_job_report_cursor`.
    #[inline]
    #[must_use]
    pub const fn injected_cursor_faults(&self) -> usize {
        self.injected_cursor_faults
    }

    /// Return total transient persistence faults injected across accepted, rejected, and cursor writes.
    #[inline]
    #[must_use]
    pub const fn total_injected_faults(&self) -> usize {
        self.injected_accepted_faults + self.injected_rejected_faults + self.injected_cursor_faults
    }

    const fn should_inject_fault(&mut self) -> bool {
        if self.fault_pct.is_zero() || self.max_consecutive_faults == 0 {
            return false;
        }
        if self.consecutive_faults >= self.max_consecutive_faults {
            self.consecutive_faults = 0;
            return false;
        }
        if self.rng.chance_percent(self.fault_pct.as_u8()) {
            self.consecutive_faults += 1;
            true
        } else {
            self.consecutive_faults = 0;
            false
        }
    }
}

impl EventLogStore for FaultyEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(
            event,
            &symbiote_runtime::AcceptedReportMetadata::default(),
        )
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        metadata: &symbiote_runtime::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_accepted_faults += 1;
            return Err(StoreError::Io {
                op: StoreIoOp::WriteFile,
                kind: StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(
        &self,
        event_id: EventId,
    ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(symbiote_kernel::JobId, symbiote_runtime::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_rejected_faults += 1;
            return Err(StoreError::Io {
                op: StoreIoOp::WriteFile,
                kind: StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: symbiote_kernel::JobId,
        next_expected: symbiote_runtime::JobReportCursor,
    ) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_cursor_faults += 1;
            return Err(StoreError::Io {
                op: StoreIoOp::WriteFile,
                kind: StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_job_report_cursor(job, next_expected)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<symbiote_kernel::JobId, symbiote_runtime::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[cfg(test)]
#[path = "../tests/unit/store.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/store.rs"]
mod proptests;
