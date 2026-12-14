//! Deterministic fault-injecting [`EventLogStore`] wrapper for DST store-fault chaos.

use symbiote_atlas::PatternCatalog;
use symbiote_context::Context;
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{CapabilityId, Fact, SessionId};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_runtime::{
    Coordinator, EventLogSnapshot, EventLogStore, InMemoryEventLogStore, RuntimeEnv, RuntimeError,
    StoreError, TickOutcome, WorkerPort,
};
use symbiote_scheduler::{Capacity, Ranker};

use crate::fault::Percent;
use crate::oracle::{
    OracleError, check_last_submission_ranked_prefix, check_step_invariants_with_contexts,
    check_store_parity,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;

/// Default upper bound on consecutive transient faults injected before forcing a write through.
const DEFAULT_MAX_CONSECUTIVE_FAULTS: usize = 2;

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
            Err(RuntimeError::Store(StoreError::Backend(_))) => {
                *recovered_counter += 1;
                verify(coord).map_err(SimError::Oracle)?;
            }
            Err(err) => return Err(SimError::Runtime(err)),
        }
    }
}

/// Start a `Session` on `coord`, retrying across transient `RuntimeError::Store`
/// faults while enforcing step invariants and store parity on every attempt.
pub(crate) fn start_session_with_retries<Item, P, W, E, R>(
    coord: &mut Coordinator<Item, FaultyEventLogStore, P, W, E, R>,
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
                check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)?;
                check_store_parity(&c.view(), c.store())
            },
            store_faults_recovered,
        )?);
    }
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)
}

/// Step `coord.tick()` once, handling transient `RuntimeError::Store` faults by
/// verifying step invariants and store parity and returning `Ok(None)` so the
/// caller retries the tick without dropping buffered worker reports.
pub(crate) fn step_tick_with_store_parity<Item, S, P, W, E, R>(
    coord: &mut Coordinator<Item, S, P, W, E, R>,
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
        Err(RuntimeError::Store(StoreError::Backend(_))) => {
            *store_faults_recovered += 1;
            check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                .map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            Ok(None)
        }
        Err(err) => Err(SimError::Runtime(err)),
    }
}

/// Deterministic fault-injecting [`EventLogStore`] wrapping [`InMemoryEventLogStore`].
///
/// Injects seeded transient [`StoreError::Backend`] failures on
/// `persist_accepted` and `persist_rejected` without mutating durable state,
/// bounded by `max_consecutive_faults` so retry loops always make finite
/// progress even when `fault_pct` is `Percent::HUNDRED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultyEventLogStore {
    inner: InMemoryEventLogStore,
    rng: SimRng,
    fault_pct: Percent,
    max_consecutive_faults: usize,
    consecutive_faults: usize,
    injected_accepted_faults: usize,
    injected_rejected_faults: usize,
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

    /// Return total transient persistence faults injected across accepted and rejected writes.
    #[inline]
    #[must_use]
    pub const fn total_injected_faults(&self) -> usize {
        self.injected_accepted_faults + self.injected_rejected_faults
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
            return Err(StoreError::Backend(format!(
                "simulated transient store I/O failure persisting accepted event {}",
                event.id()
            )));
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
        cursor: Option<(symbiote_kernel::JobId, symbiote_runtime::JobReportSeq)>,
    ) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_rejected_faults += 1;
            return Err(StoreError::Backend(format!(
                "simulated transient store I/O failure persisting rejected event {id}"
            )));
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: symbiote_kernel::JobId,
        next_expected: symbiote_runtime::JobReportSeq,
    ) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_rejected_faults += 1;
            return Err(StoreError::Backend(format!(
                "simulated transient store I/O failure persisting report cursor for job {}",
                job.as_u64()
            )));
        }
        self.inner.persist_job_report_cursor(job, next_expected)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<symbiote_kernel::JobId, symbiote_runtime::JobReportSeq> {
        self.inner.job_report_cursors()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, Fact, JobId, JobPhase, RetrySafetyEvidence,
        RetryWitnessId, SessionId,
    };
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, DispatchedJob, EventLogStore, InMemoryEventLogStore,
        RuntimeError, StoreError, TickKind, TickOutcome, WorkerError, WorkerJobOwnership,
        WorkerPort, WorkerReport,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::FaultyEventLogStore;
    use crate::fault::{FaultProfile, Percent};
    use crate::oracle::{check_step_invariants, check_store_parity, verify_replay_confluence};
    use crate::rng::SimSeed;
    use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};

    fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let id = EventId::try_new(1, seq).ok()?;
        let mut state = ExecutionState::new();
        state
            .apply(Proposal::new(
                id,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
            ))
            .ok()
    }

    mod faulty_event_log_store {
        use super::*;

        #[test]
        fn persist_accepted_with_metadata_only_records_metadata_after_fault_clears() {
            let checked = sample_accepted(1).map(|ev| {
                let j1 = JobId::const_new::<1>();
                let s2 = symbiote_runtime::JobReportSeq::const_new::<2>();
                let meta = symbiote_runtime::AcceptedReportMetadata {
                    report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(12345)),
                    expansion_identity: Some(symbiote_runtime::ExpansionProposalIdentity::Inline),
                    succeeded_outcome: Some(GuardTag::const_new::<1>()),
                    job_report_cursor: Some((j1, s2)),
                };
                let mut flaky = FaultyEventLogStore::new(SimSeed(11), Percent::HUNDRED)
                    .with_max_consecutive_faults(1);
                assert!(matches!(
                    flaky.persist_accepted_with_metadata(&ev, &meta),
                    Err(StoreError::Backend(_))
                ));
                assert_eq!(flaky.accepted_report_metadata(ev.id()), None);
                assert!(flaky.job_report_cursors().is_empty());
                assert_eq!(flaky.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                assert_eq!(flaky.accepted_report_metadata(ev.id()), Some(meta));
                assert_eq!(flaky.job_report_cursors().get(&j1), Some(&s2));
            });
            assert_eq!(checked, Some(()));
        }

        mod event_log_store {
            use super::*;

            mod persist_rejected_with_cursor {
                use super::*;

                #[test]
                fn injects_fault_without_advancing_cursor_then_persists_on_retry() {
                    let checked = EventId::try_new(2, 1).ok().map(|rej_id| {
                        let j1 = JobId::const_new::<1>();
                        let s3 = symbiote_runtime::JobReportSeq::const_new::<3>();
                        let mut flaky = FaultyEventLogStore::new(SimSeed(13), Percent::HUNDRED)
                            .with_max_consecutive_faults(1);
                        assert!(matches!(
                            flaky.persist_rejected_with_cursor(rej_id, "refused", Some((j1, s3))),
                            Err(StoreError::Backend(_))
                        ));
                        assert!(flaky.job_report_cursors().is_empty());
                        assert_eq!(
                            flaky.persist_rejected_with_cursor(rej_id, "refused", Some((j1, s3))),
                            Ok(())
                        );
                        assert_eq!(flaky.job_report_cursors().get(&j1), Some(&s3));
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod persist_job_report_cursor {
                use super::*;

                #[test]
                fn injects_fault_without_mutating_inner_then_persists_on_retry() {
                    let j1 = JobId::const_new::<1>();
                    let s4 = symbiote_runtime::JobReportSeq::const_new::<4>();
                    let mut flaky = FaultyEventLogStore::new(SimSeed(17), Percent::HUNDRED)
                        .with_max_consecutive_faults(1);
                    assert!(matches!(
                        flaky.persist_job_report_cursor(j1, s4),
                        Err(StoreError::Backend(_))
                    ));
                    assert!(flaky.job_report_cursors().is_empty());
                    assert_eq!(flaky.persist_job_report_cursor(j1, s4), Ok(()));
                    assert_eq!(flaky.job_report_cursors().get(&j1), Some(&s4));
                }
            }

            mod job_report_cursors {
                use super::*;

                #[test]
                fn reflects_only_successfully_persisted_cursors() {
                    let j1 = JobId::const_new::<1>();
                    let s2 = symbiote_runtime::JobReportSeq::const_new::<2>();
                    let mut clean = FaultyEventLogStore::new(SimSeed(19), Percent::ZERO);
                    assert!(clean.job_report_cursors().is_empty());
                    assert_eq!(clean.persist_job_report_cursor(j1, s2), Ok(()));
                    assert_eq!(clean.job_report_cursors().get(&j1), Some(&s2));
                }
            }
        }

        #[test]
        fn injects_transient_faults_without_mutating_inner_and_respects_consecutive_cap() {
            let checked =
                sample_accepted(1).zip(EventId::try_new(2, 1).ok()).map(|(ev, rej_id)| {
                    // Clean percentage injects zero faults.
                    let mut clean = FaultyEventLogStore::new(SimSeed(1), Percent::ZERO);
                    assert_eq!(clean.fault_pct(), Percent::ZERO);
                    assert_eq!(clean.persist_accepted(&ev), Ok(()));
                    assert_eq!(clean.persist_rejected(rej_id, "refused"), Ok(()));
                    assert_eq!(clean.total_injected_faults(), 0);
                    assert_eq!(clean.inner().accepted().len(), 1);
                    assert_eq!(clean.inner().rejected_reasons().len(), 1);

                    // Zero consecutive cap disables fault injection even at 100%.
                    let mut uncapped = FaultyEventLogStore::new(SimSeed(1), Percent::HUNDRED)
                        .with_max_consecutive_faults(0);
                    assert_eq!(uncapped.persist_accepted(&ev), Ok(()));
                    assert_eq!(uncapped.total_injected_faults(), 0);

                    // 100% fault rate with cap 1 fails first attempt and succeeds on immediate retry.
                    let mut flaky = FaultyEventLogStore::new(SimSeed(7), Percent::HUNDRED)
                        .with_max_consecutive_faults(1);
                    assert!(matches!(flaky.persist_accepted(&ev), Err(StoreError::Backend(_))));
                    assert!(flaky.inner().is_empty());
                    assert_eq!(flaky.injected_accepted_faults(), 1);
                    assert_eq!(flaky.persist_accepted(&ev), Ok(()));
                    assert_eq!(flaky.inner().accepted().len(), 1);

                    assert!(matches!(
                        flaky.persist_rejected(rej_id, "stale"),
                        Err(StoreError::Backend(_))
                    ));
                    assert_eq!(flaky.inner().rejected_reasons().len(), 0);
                    assert_eq!(flaky.injected_rejected_faults(), 1);
                    assert_eq!(flaky.total_injected_faults(), 2);
                    assert_eq!(flaky.persist_rejected(rej_id, "stale"), Ok(()));
                    assert_eq!(flaky.inner().rejected_reasons().len(), 1);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn coordinator_preserves_store_parity_and_pending_reports_across_accepted_and_rejected_faults()
         {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let init = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked = wf.zip(init).map(|(wf, init)| {
                let store = FaultyEventLogStore::new(SimSeed(9), Percent::HUNDRED)
                    .with_max_consecutive_faults(1);
                let mut worker = SimWorker::new(SimSeed(3), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
                let _ = worker.register_capability(
                    CapabilityId::const_new::<1>(),
                    CapabilityBehavior::ok("done"),
                );

                let capacity = Capacity::const_new::<2>();
                let mut coord = Coordinator::new(
                    store,
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, CausalFifoRanker),
                    ContextStore::new(),
                );

                // First start_session fails transiently with zero state mutation; retry succeeds.
                let first_start = coord.start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    init.clone(),
                    GuardTag::const_new::<1>(),
                );
                assert!(matches!(first_start, Err(RuntimeError::Store(StoreError::Backend(_)))));
                assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                assert!(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init,
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));

                let mut cancel_requested = false;
                let mut store_errors = 0usize;
                let mut completed_ctx = Vec::new();
                for _ in 0..64 {
                    match coord.tick() {
                        Err(RuntimeError::Store(_)) => {
                            store_errors += 1;
                        }
                        Ok(TickOutcome::Completed(exit_tokens)) => {
                            assert_eq!(check_step_invariants(&coord.view(), capacity), Ok(()));
                            assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                            completed_ctx = exit_tokens
                                .first()
                                .and_then(|tok| coord.contexts().get(*tok.data()))
                                .map_or_default(|c| c.items().to_vec());
                            break;
                        }
                        Ok(TickOutcome::Progressed(accepted)) => {
                            if matches!(accepted.payload(), Fact::JobRunning { .. })
                                && !cancel_requested
                            {
                                cancel_requested = true;
                                while let Err(RuntimeError::Store(_)) =
                                    coord.request_cancel(JobId::const_new::<1>())
                                {
                                    store_errors += 1;
                                    assert_eq!(
                                        check_store_parity(&coord.view(), coord.store()),
                                        Ok(())
                                    );
                                }
                            }
                        }
                        Ok(TickOutcome::ReportRefused { .. }) => {}
                        Ok(TickOutcome::Blocked(_)) => {
                            let _ = coord.worker_mut().step_delivery();
                        }
                        other => {
                            assert!(other.is_ok(), "unexpected tick outcome: {other:?}");
                            break;
                        }
                    }
                    assert_eq!(check_step_invariants(&coord.view(), capacity), Ok(()));
                    assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                }

                assert_eq!(completed_ctx, vec!["goal".to_owned(), "done".to_owned()]);
                assert!(store_errors > 0);
                assert!(coord.store().injected_accepted_faults() > 0);
                assert!(coord.store().injected_rejected_faults() > 0);
                let snapshot = coord.store().load_snapshot();
                assert!(snapshot.is_ok());
                if let Ok(snap) = snapshot {
                    assert_eq!(snap.rejected.len(), 1);
                    assert!(verify_replay_confluence(&snap, 55, 8).is_ok());
                }
            });
            assert_eq!(checked, Some(()));
        }

        struct ReconcilingSimWorker {
            inner: SimWorker,
            injected: VecDeque<WorkerReport<String>>,
        }

        impl WorkerPort<String> for ReconcilingSimWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                self.inner.dispatch(job)
            }

            fn send_cancel(&mut self, job: JobId) {
                self.inner.send_cancel(job);
            }

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.injected.pop_front().or_else(|| self.inner.poll_report())
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                if let Some(rep) = self.injected.front() {
                    return Some(rep.clone());
                }
                self.inner.poll_durable_report()
            }

            fn acknowledge_report(&mut self, job: JobId) {
                if self.injected.front().is_some_and(|rep| rep.job_id() == job) {
                    drop(self.injected.pop_front());
                } else {
                    self.inner.acknowledge_report(job);
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                self.injected.front().cloned().or_else(|| self.inner.unacknowledged_report())
            }

            fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                if self.injected.iter().any(|rep| rep.job_id() == job) {
                    WorkerJobOwnership::Owned
                } else {
                    self.inner.job_ownership(job)
                }
            }

            fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
                self.inner.session_binding()
            }

            fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
                if self.injected.is_empty() {
                    self.inner.retention_state()
                } else {
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                }
            }

            fn bind_session(
                &mut self,
                binding: symbiote_runtime::SessionBinding,
            ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                self.inner.bind_session(binding)
            }
        }

        fn crash_on_failed_job_succeeded_append()
        -> Option<(InMemoryEventLogStore, SimWorker, ContextStore<String>)> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let capacity = Capacity::const_new::<1>();

            let mut worker = SimWorker::new(SimSeed(41), FaultProfile::clean());
            let _ = worker.register_capability(
                CapabilityId::const_new::<1>(),
                CapabilityBehavior::ok("done"),
            );

            let mut before = Coordinator::new(
                FaultyEventLogStore::new(SimSeed(19), Percent::ZERO),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(capacity, CausalFifoRanker),
                ContextStore::new(),
            );
            before.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.worker_mut().step_delivery(), 1);
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
            assert_eq!(before.worker_mut().step_delivery(), 1);

            let mut failing_store = FaultyEventLogStore::new(SimSeed(23), Percent::HUNDRED)
                .with_max_consecutive_faults(1);
            for ev in before.store().inner().accepted() {
                failing_store.inner.persist_accepted(ev).ok()?;
            }
            let mut failing_coord = Coordinator::recover(
                failing_store,
                InMemoryPatternCatalog::new(),
                before.worker().clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(capacity, CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;

            assert!(matches!(failing_coord.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(failing_coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));
            let store = failing_coord.store().inner().clone();
            let worker = failing_coord.worker().clone();
            let contexts = failing_coord.contexts().clone();
            drop(failing_coord);
            Some((store, worker, contexts))
        }

        #[test]
        fn failed_terminal_append_crash_recovers_with_retained_and_fresh_sim_workers() {
            let checked = (|| -> Option<()> {
                let capacity = Capacity::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let (pre_crash_store, retained_worker, pre_crash_contexts) =
                    crash_on_failed_job_succeeded_append()?;

                // Path A: Retained SimWorker redelivers unacknowledged JobSucceeded and completes.
                let mut retained = Coordinator::recover(
                    pre_crash_store.clone(),
                    InMemoryPatternCatalog::new(),
                    retained_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, CausalFifoRanker),
                    pre_crash_contexts.clone(),
                )
                .ok()?;
                assert_eq!(retained.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(retained.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                assert_eq!(check_step_invariants(&retained.view(), capacity), Ok(()));
                assert_eq!(check_store_parity(&retained.view(), retained.store()), Ok(()));
                let retained_snap = retained.store().load_snapshot().ok()?;
                assert!(verify_replay_confluence(&retained_snap, 101, 8).is_ok());

                // Path B: Fresh empty worker transitions Running -> InDoubt, retries, and completes.
                let mut fresh_inner = SimWorker::new(SimSeed(42), FaultProfile::clean());
                let _ = fresh_inner.register_capability(
                    CapabilityId::const_new::<1>(),
                    CapabilityBehavior::ok("done"),
                );
                let mut fresh = Coordinator::recover(
                    pre_crash_store,
                    InMemoryPatternCatalog::new(),
                    ReconcilingSimWorker { inner: fresh_inner, injected: VecDeque::new() },
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, CausalFifoRanker),
                    pre_crash_contexts,
                )
                .ok()?;
                let marked = fresh.tick().ok()?;
                assert!(matches!(
                    marked,
                    TickOutcome::Progressed(ref acc)
                        if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
                ));
                assert_eq!(fresh.view().job(j1).map(|r| r.phase), Some(JobPhase::InDoubt));

                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                fresh
                    .worker_mut()
                    .injected
                    .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
                let evidence_ev = match fresh.tick().ok()? {
                    TickOutcome::Progressed(acc) => acc.id(),
                    _ => return None,
                };
                assert!(fresh.retry_job(j1, evidence_ev).is_ok());

                let mut completed_ctx = Vec::new();
                for _ in 0..16 {
                    match fresh.tick().ok()? {
                        TickOutcome::Completed(toks) => {
                            completed_ctx = toks
                                .first()
                                .and_then(|tok| fresh.contexts().get(*tok.data()))
                                .map_or_default(|ctx| ctx.items().to_vec());
                            break;
                        }
                        TickOutcome::Blocked(_) => {
                            let _ = fresh.worker_mut().inner.step_delivery();
                        }
                        TickOutcome::Progressed(_) => {}
                        _ => return None,
                    }
                    assert_eq!(check_step_invariants(&fresh.view(), capacity), Ok(()));
                    assert_eq!(check_store_parity(&fresh.view(), fresh.store()), Ok(()));
                }
                assert_eq!(completed_ctx, vec!["goal".to_owned(), "done".to_owned()]);
                let fresh_snap = fresh.store().load_snapshot().ok()?;
                assert!(verify_replay_confluence(&fresh_snap, 202, 8).is_ok());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::EventId;
    use symbiote_runtime::EventLogStore;

    use super::FaultyEventLogStore;
    use crate::fault::Percent;
    use crate::rng::SimSeed;

    mod faulty_event_log_store {
        use super::*;

        proptest! {
            #[test]
            fn retries_always_converge_within_consecutive_cap_and_are_deterministic(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=4,
            ) {
                if let Ok(pct) = Percent::try_new(raw_pct) {
                    let mut a = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    let mut b = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    for seq in 1u64..=8 {
                        if let Ok(id) = EventId::try_new(2, seq) {
                            let mut attempts_a = 0usize;
                            while a.persist_rejected(id, "refused").is_err() {
                                attempts_a += 1;
                                prop_assert!(attempts_a <= cap);
                            }
                            let mut attempts_b = 0usize;
                            while b.persist_rejected(id, "refused").is_err() {
                                attempts_b += 1;
                                prop_assert!(attempts_b <= cap);
                            }
                            prop_assert_eq!(attempts_a, attempts_b);
                        }
                    }
                    prop_assert_eq!(a, b);
                }
            }

            #[test]
            fn persist_accepted_with_metadata_converges_and_preserves_metadata(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=4,
                raw_digest in any::<u128>(),
            ) {
                if let (Ok(pct), Ok(wf), Ok(id)) = (
                    Percent::try_new(raw_pct),
                    symbiote_atlas::sequence(vec![symbiote_kernel::CapabilityId::const_new::<1>()]),
                    EventId::try_new(1, 1),
                ) {
                    let mut state = symbiote_kernel::ExecutionState::new();
                    if let Ok(ev) = state.apply(symbiote_event_log::Proposal::new(
                        id,
                        symbiote_kernel::Command::StartSession {
                            session: symbiote_kernel::SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                            entry_outcome: symbiote_petri::GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    )) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let s2 = symbiote_runtime::JobReportSeq::const_new::<2>();
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                raw_digest,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::Inline,
                            ),
                            succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                            job_report_cursor: Some((j1, s2)),
                        };
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store.persist_accepted_with_metadata(&ev, &meta).is_err() {
                            prop_assert_eq!(store.accepted_report_metadata(ev.id()), None);
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta));
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(s2));
                    }
                }
            }
        }

        mod event_log_store {
            use super::*;

            mod persist_rejected_with_cursor {
                use super::*;

                proptest! {
                    #[test]
                    fn converges_and_advances_cursor_after_faults_clear(
                        seed in any::<u64>(),
                        raw_pct in 0u8..=100,
                        cap in 0usize..=4,
                        seq_raw in 1u64..=32,
                    ) {
                        if let (Ok(pct), Ok(id), Ok(seq)) = (
                            Percent::try_new(raw_pct),
                            EventId::try_new(2, 1),
                            symbiote_runtime::JobReportSeq::try_new(seq_raw),
                        ) {
                            let j1 = symbiote_kernel::JobId::const_new::<1>();
                            let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                                .with_max_consecutive_faults(cap);
                            let mut attempts = 0usize;
                            while store
                                .persist_rejected_with_cursor(id, "refused", Some((j1, seq)))
                                .is_err()
                            {
                                prop_assert!(store.job_report_cursors().is_empty());
                                attempts += 1;
                                prop_assert!(attempts <= cap);
                            }
                            prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(seq));
                        }
                    }
                }
            }

            mod persist_job_report_cursor {
                use super::*;

                proptest! {
                    #[test]
                    fn converges_and_persists_cursor_after_faults_clear(
                        seed in any::<u64>(),
                        raw_pct in 0u8..=100,
                        cap in 0usize..=4,
                        seq_raw in 1u64..=32,
                    ) {
                        if let (Ok(pct), Ok(seq)) = (
                            Percent::try_new(raw_pct),
                            symbiote_runtime::JobReportSeq::try_new(seq_raw),
                        ) {
                            let j1 = symbiote_kernel::JobId::const_new::<1>();
                            let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                                .with_max_consecutive_faults(cap);
                            let mut attempts = 0usize;
                            while store.persist_job_report_cursor(j1, seq).is_err() {
                                prop_assert!(store.job_report_cursors().is_empty());
                                attempts += 1;
                                prop_assert!(attempts <= cap);
                            }
                            prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(seq));
                        }
                    }
                }
            }

            mod job_report_cursors {
                use super::*;

                proptest! {
                    #[test]
                    fn returns_maximum_cursor_persisted_across_faulty_retries(
                        seed in any::<u64>(),
                        raw_pct in 0u8..=100,
                        cap in 0usize..=3,
                        seqs in prop::collection::vec(1u64..=32, 1..=6),
                    ) {
                        if let Ok(pct) = Percent::try_new(raw_pct) {
                            let j1 = symbiote_kernel::JobId::const_new::<1>();
                            let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                                .with_max_consecutive_faults(cap);
                            let mut max_seq = None::<symbiote_runtime::JobReportSeq>;
                            for seq_raw in seqs {
                                if let Ok(seq) = symbiote_runtime::JobReportSeq::try_new(seq_raw) {
                                    while store.persist_job_report_cursor(j1, seq).is_err() {}
                                    max_seq = Some(match max_seq {
                                        Some(prev) => prev.max(seq),
                                        None => seq,
                                    });
                                }
                            }
                            if let Some(expected) = max_seq {
                                prop_assert_eq!(
                                    store.job_report_cursors().get(&j1).copied(),
                                    Some(expected)
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
