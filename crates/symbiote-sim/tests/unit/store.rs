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
    RuntimeError, StoreError, TickKind, TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort,
    WorkerReport,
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

fn sample_worker_succeeded(
    seq: u64,
    job: JobId,
    outcome: GuardTag,
    with_expansion: bool,
) -> Option<Accepted<Fact>> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let id = EventId::try_new(2, seq).ok()?;
    let mut log = symbiote_event_log::EventLog::<Fact>::new();
    let fact = Fact::JobSucceeded {
        job,
        outcome,
        output_context_id: ContextId::const_new::<2>(),
        proposed_expansion: with_expansion.then_some(wf),
        causes: Vec::new(),
    };
    log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()
}

mod faulty_event_log_store {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use symbiote_atlas::fan_out_join;
    use symbiote_runtime::EventLogSnapshot;

    use super::*;
    use crate::oracle::OracleError;
    use crate::scenario::SimError;
    use crate::store::{
        retry_store_write, start_session_with_retries, step_tick_with_store_parity,
    };

    mod injected_cursor_faults {
        use super::*;

        #[test]
        fn tracks_standalone_cursor_faults_separately_from_rejected_faults() {
            let j1 = JobId::const_new::<1>();
            let c2 = symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<2>(),
            );
            let mut flaky = FaultyEventLogStore::new(SimSeed(23), Percent::HUNDRED)
                .with_max_consecutive_faults(1);
            assert_eq!(flaky.injected_cursor_faults(), 0);
            assert!(matches!(flaky.persist_job_report_cursor(j1, c2), Err(StoreError::Io { .. })));
            assert_eq!(flaky.injected_cursor_faults(), 1);
            assert_eq!(flaky.injected_rejected_faults(), 0);
            assert_eq!(flaky.injected_accepted_faults(), 0);
            assert_eq!(flaky.persist_job_report_cursor(j1, c2), Ok(()));
            assert_eq!(flaky.injected_cursor_faults(), 1);
        }
    }

    mod total_injected_faults {
        use super::*;

        #[test]
        fn sums_accepted_rejected_and_cursor_faults() {
            let checked =
                sample_accepted(1).zip(EventId::try_new(2, 1).ok()).map(|(ev, rej_id)| {
                    let j1 = JobId::const_new::<1>();
                    let c2 = symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::const_new::<2>(),
                    );
                    let mut flaky = FaultyEventLogStore::new(SimSeed(29), Percent::HUNDRED)
                        .with_max_consecutive_faults(1);
                    assert!(flaky.persist_accepted(&ev).is_err());
                    assert_eq!(flaky.persist_accepted(&ev), Ok(()));
                    assert!(flaky.persist_rejected(rej_id, "r").is_err());
                    assert_eq!(flaky.persist_rejected(rej_id, "r"), Ok(()));
                    assert!(flaky.persist_job_report_cursor(j1, c2).is_err());
                    assert_eq!(flaky.persist_job_report_cursor(j1, c2), Ok(()));
                    assert_eq!(flaky.injected_accepted_faults(), 1);
                    assert_eq!(flaky.injected_rejected_faults(), 1);
                    assert_eq!(flaky.injected_cursor_faults(), 1);
                    assert_eq!(flaky.total_injected_faults(), 3);
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod event_log_store {
        use super::*;

        mod persist_accepted_with_metadata {
            use super::*;

            #[test]
            fn only_records_metadata_after_fault_clears() {
                let j1 = JobId::const_new::<1>();
                let checked =
                    sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), true).map(|ev| {
                        let c2 = symbiote_runtime::JobReportCursor::Next(
                            symbiote_runtime::JobReportSeq::const_new::<2>(),
                        );
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                12345,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::Inline,
                            ),
                            resolved_pattern: None,
                            succeeded_outcome: Some(GuardTag::const_new::<1>()),
                            job_report_cursor: Some((j1, c2)),
                        };
                        let mut flaky = FaultyEventLogStore::new(SimSeed(11), Percent::HUNDRED)
                            .with_max_consecutive_faults(1);
                        assert!(matches!(
                            flaky.persist_accepted_with_metadata(&ev, &meta),
                            Err(StoreError::Io { .. })
                        ));
                        assert_eq!(flaky.accepted_report_metadata(ev.id()), None);
                        assert!(flaky.job_report_cursors().is_empty());
                        assert_eq!(flaky.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        assert_eq!(flaky.accepted_report_metadata(ev.id()), Some(meta));
                        assert_eq!(flaky.job_report_cursors().get(&j1), Some(&c2));
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod accepted_report_metadata {
            use super::*;

            #[test]
            fn returns_none_before_persist_and_exact_metadata_after_persist() {
                let j1 = JobId::const_new::<1>();
                let checked = sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), false)
                    .map(|ev| {
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                99,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::None,
                            ),
                            resolved_pattern: None,
                            succeeded_outcome: Some(GuardTag::const_new::<1>()),
                            job_report_cursor: None,
                        };
                        let mut clean = FaultyEventLogStore::new(SimSeed(12), Percent::ZERO);
                        assert_eq!(clean.accepted_report_metadata(ev.id()), None);
                        assert_eq!(clean.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        assert_eq!(clean.accepted_report_metadata(ev.id()), Some(meta));
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            #[test]
            fn injects_fault_without_advancing_cursor_then_persists_on_retry() {
                let checked = EventId::try_new(2, 1).ok().map(|rej_id| {
                    let j1 = JobId::const_new::<1>();
                    let c3 = symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::const_new::<3>(),
                    );
                    let mut flaky = FaultyEventLogStore::new(SimSeed(13), Percent::HUNDRED)
                        .with_max_consecutive_faults(1);
                    assert!(matches!(
                        flaky.persist_rejected_with_cursor(rej_id, "refused", Some((j1, c3))),
                        Err(StoreError::Io { .. })
                    ));
                    assert!(flaky.job_report_cursors().is_empty());
                    assert_eq!(flaky.injected_rejected_faults(), 1);
                    assert_eq!(flaky.injected_cursor_faults(), 0);
                    assert_eq!(
                        flaky.persist_rejected_with_cursor(rej_id, "refused", Some((j1, c3))),
                        Ok(())
                    );
                    assert_eq!(flaky.job_report_cursors().get(&j1), Some(&c3));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            #[test]
            fn injects_fault_without_mutating_inner_then_persists_on_retry() {
                let j1 = JobId::const_new::<1>();
                let c4 = symbiote_runtime::JobReportCursor::Next(
                    symbiote_runtime::JobReportSeq::const_new::<4>(),
                );
                let mut flaky = FaultyEventLogStore::new(SimSeed(17), Percent::HUNDRED)
                    .with_max_consecutive_faults(1);
                assert!(matches!(
                    flaky.persist_job_report_cursor(j1, c4),
                    Err(StoreError::Io { .. })
                ));
                assert!(flaky.job_report_cursors().is_empty());
                assert_eq!(flaky.injected_cursor_faults(), 1);
                assert_eq!(flaky.injected_rejected_faults(), 0);
                assert_eq!(flaky.persist_job_report_cursor(j1, c4), Ok(()));
                assert_eq!(flaky.job_report_cursors().get(&j1), Some(&c4));
            }
        }

        mod job_report_cursors {
            use super::*;

            #[test]
            fn reflects_only_successfully_persisted_cursors() {
                let j1 = JobId::const_new::<1>();
                let c2 = symbiote_runtime::JobReportCursor::Next(
                    symbiote_runtime::JobReportSeq::const_new::<2>(),
                );
                let mut clean = FaultyEventLogStore::new(SimSeed(19), Percent::ZERO);
                assert!(clean.job_report_cursors().is_empty());
                assert_eq!(clean.persist_job_report_cursor(j1, c2), Ok(()));
                assert_eq!(clean.job_report_cursors().get(&j1), Some(&c2));
            }
        }
    }

    #[test]
    fn injects_transient_faults_without_mutating_inner_and_respects_consecutive_cap() {
        let checked = sample_accepted(1).zip(EventId::try_new(2, 1).ok()).map(|(ev, rej_id)| {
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
            assert!(matches!(flaky.persist_accepted(&ev), Err(StoreError::Io { .. })));
            assert!(flaky.inner().is_empty());
            assert_eq!(flaky.injected_accepted_faults(), 1);
            assert_eq!(flaky.persist_accepted(&ev), Ok(()));
            assert_eq!(flaky.inner().accepted().len(), 1);

            assert!(matches!(flaky.persist_rejected(rej_id, "stale"), Err(StoreError::Io { .. })));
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
            assert!(matches!(first_start, Err(RuntimeError::Store(StoreError::Io { .. }))));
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

        fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
            self.inner.send_cancel(job, signal);
        }

        fn producer_provenance(
            &self,
            job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            self.inner.producer_provenance(job)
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

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            self.inner.poll_sequenced_report()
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

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            self.inner.unacknowledged_report_seq()
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.injected.iter().any(|rep| rep.job_id() == job) {
                WorkerJobOwnership::Owned
            } else {
                self.inner.job_ownership(job)
            }
        }

        fn next_job_deadline(
            &self,
            target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            self.inner.next_job_deadline(target)
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            self.inner.current_epoch_millis()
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

        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }

        fn bind_session(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.inner.bind_session(binding)
        }

        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            self.inner.session_initial_context()
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == expected_initial_context),
                expected,
            )
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.inner.bind_session_with_context(binding, initial_context)
        }

        fn restore_job_report_cursor(
            &mut self,
            job: JobId,
            cursor: symbiote_runtime::JobReportCursor,
        ) {
            self.inner.restore_job_report_cursor(job, cursor);
        }

        fn deliver_steering_guidance(
            &mut self,
            job: JobId,
            guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
            self.inner.deliver_steering_guidance(job, guidance);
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
        let _ = worker
            .register_capability(CapabilityId::const_new::<1>(), CapabilityBehavior::ok("done"));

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
        assert_eq!(
            before.view().job(j1).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
        assert_eq!(before.worker_mut().step_delivery(), 1);

        let mut failing_store =
            FaultyEventLogStore::new(SimSeed(23), Percent::HUNDRED).with_max_consecutive_faults(1);
        failing_store.inner = before.store().inner().clone();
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
        assert_eq!(
            failing_coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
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
            assert_eq!(
                fresh.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::InDoubt)
            );

            let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
            fresh
                .worker_mut()
                .injected
                .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
            let evidence_ev = match fresh.tick().ok()? {
                TickOutcome::Progressed(acc) => acc.id(),
                TickOutcome::ReportRefused { .. }
                | TickOutcome::ReportDropped { .. }
                | TickOutcome::Completed(_)
                | TickOutcome::Blocked(_)
                | TickOutcome::Stuck(_)
                | TickOutcome::Idle => return None,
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
                    TickOutcome::ReportRefused { .. }
                    | TickOutcome::ReportDropped { .. }
                    | TickOutcome::Stuck(_)
                    | TickOutcome::Idle => return None,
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

    struct DivergentLoadStore {
        inner: InMemoryEventLogStore,
        fail_next_persist: std::sync::Arc<core::sync::atomic::AtomicBool>,
    }

    impl EventLogStore for DivergentLoadStore {
        fn load_snapshot(&self) -> Result<symbiote_runtime::EventLogSnapshot, StoreError> {
            Ok(symbiote_runtime::EventLogSnapshot::default())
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
            if self.fail_next_persist.swap(false, core::sync::atomic::Ordering::AcqRel) {
                return Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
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
            self.inner.persist_rejected(id, reason)
        }

        fn persist_rejected_with_cursor(
            &mut self,
            id: EventId,
            reason: &str,
            cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
        ) -> Result<(), StoreError> {
            self.inner.persist_rejected_with_cursor(id, reason, cursor)
        }

        fn persist_job_report_cursor(
            &mut self,
            job: JobId,
            cursor: symbiote_runtime::JobReportCursor,
        ) -> Result<(), StoreError> {
            self.inner.persist_job_report_cursor(job, cursor)
        }

        fn job_report_cursors(
            &self,
        ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    struct ParityFailOnceStore {
        inner: InMemoryEventLogStore,
        fail_next: std::sync::Arc<core::sync::atomic::AtomicBool>,
    }

    impl EventLogStore for ParityFailOnceStore {
        fn load_snapshot(&self) -> Result<symbiote_runtime::EventLogSnapshot, StoreError> {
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
            if self.fail_next.swap(false, core::sync::atomic::Ordering::AcqRel) {
                return Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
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
            self.inner.persist_rejected(id, reason)
        }

        fn persist_rejected_with_cursor(
            &mut self,
            id: EventId,
            reason: &str,
            cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
        ) -> Result<(), StoreError> {
            self.inner.persist_rejected_with_cursor(id, reason, cursor)
        }

        fn persist_job_report_cursor(
            &mut self,
            job: JobId,
            cursor: symbiote_runtime::JobReportCursor,
        ) -> Result<(), StoreError> {
            self.inner.persist_job_report_cursor(job, cursor)
        }

        fn job_report_cursors(
            &self,
        ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    struct FlipRanker {
        calls: core::sync::atomic::AtomicUsize,
    }

    impl symbiote_scheduler::Ranker for FlipRanker {
        type Key = u64;

        fn rank(&self, job: &symbiote_kernel::CreatedJobSummary) -> Self::Key {
            let phase = (self.calls.fetch_add(1, core::sync::atomic::Ordering::AcqRel) / 2) % 2;
            if phase == 1 { u64::MAX - job.job_id.as_u64() } else { job.job_id.as_u64() }
        }
    }

    #[test]
    fn retry_store_write_surfaces_verify_oracle_and_non_store_runtime_errors() {
        let mut state = 0usize;
        let mut recovered = 0usize;
        let oracle_err = retry_store_write(
            &mut state,
            |_| {
                Err::<(), _>(RuntimeError::Store(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
                }))
            },
            |_| Err(OracleError::StateMismatch { field: "parity" }),
            &mut recovered,
        );
        assert_eq!(recovered, 1);
        assert_eq!(
            oracle_err,
            Err(SimError::Oracle(OracleError::StateMismatch { field: "parity" }))
        );

        let runtime_err = retry_store_write(
            &mut state,
            |_| Err::<(), _>(RuntimeError::Kernel(symbiote_kernel::KernelError::SessionNotStarted)),
            |_| Ok(()),
            &mut recovered,
        );
        assert_eq!(
            runtime_err,
            Err(SimError::Runtime(RuntimeError::Kernel(
                symbiote_kernel::KernelError::SessionNotStarted,
            )))
        );
    }

    #[test]
    fn start_session_with_retries_surfaces_runtime_and_oracle_errors_for_clean_and_faulty_stores() {
        let checked = sequence(vec![CapabilityId::const_new::<1>()])
            .ok()
            .zip(Context::try_new(vec!["goal".to_owned()]).ok())
            .map(|(wf, ctx)| {
                let cap = Capacity::const_new::<2>();
                let mut clean_coord = Coordinator::new(
                    FaultyEventLogStore::new(SimSeed(1), Percent::ZERO),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    SimWorker::new(SimSeed(1), FaultProfile::clean()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(cap, CausalFifoRanker),
                    ContextStore::new(),
                );
                let mut recovered = 0usize;
                assert_eq!(
                    start_session_with_retries(
                        &mut clean_coord,
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        ctx.clone(),
                        GuardTag::const_new::<1>(),
                        cap,
                        &mut recovered,
                    ),
                    Ok(())
                );
                assert!(matches!(
                    start_session_with_retries(
                        &mut clean_coord,
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        ctx.clone(),
                        GuardTag::const_new::<1>(),
                        cap,
                        &mut recovered,
                    ),
                    Err(SimError::Runtime(_))
                ));

                let mut faulty_coord = Coordinator::new(
                    FaultyEventLogStore::new(SimSeed(2), Percent::HUNDRED)
                        .with_max_consecutive_faults(1),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    SimWorker::new(SimSeed(2), FaultProfile::clean()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(cap, CausalFifoRanker),
                    ContextStore::new(),
                );
                assert_eq!(
                    start_session_with_retries(
                        &mut faulty_coord,
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        ctx.clone(),
                        GuardTag::const_new::<1>(),
                        cap,
                        &mut recovered,
                    ),
                    Ok(())
                );
                assert!(matches!(
                    start_session_with_retries(
                        &mut faulty_coord,
                        SessionId::const_new::<1>(),
                        wf,
                        ctx,
                        GuardTag::const_new::<1>(),
                        cap,
                        &mut recovered,
                    ),
                    Err(SimError::Runtime(_))
                ));
            });
        assert_eq!(checked, Some(()));
    }

    fn fan_out_wf_and_ctx()
    -> Option<(symbiote_petri::WorkflowNet<CapabilityId, GuardTag>, Context<String>)> {
        fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()
        .zip(Context::try_new(vec!["goal".to_owned()]).ok())
    }

    #[test]
    fn step_tick_with_store_parity_surfaces_runtime_and_snapshot_mismatch_errors() {
        let checked = fan_out_wf_and_ctx().map(|(wf, ctx)| {
            let mut art_fail_coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                SimWorker::new(SimSeed(1), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            )
            .with_artifact_store(crate::ports::SimArtifactStore::new(SimSeed(1), Percent::HUNDRED));
            assert!(
                art_fail_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        ctx.clone(),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            let mut ticks = 0usize;
            let mut recovered = 0usize;
            assert!(
                step_tick_with_store_parity(
                    &mut art_fail_coord,
                    Capacity::const_new::<2>(),
                    &mut ticks,
                    &mut recovered,
                )
                .is_ok()
            );
            assert!(matches!(
                step_tick_with_store_parity(
                    &mut art_fail_coord,
                    Capacity::const_new::<2>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Err(SimError::Runtime(RuntimeError::Artifact(_)))
            ));

            let mut divergent = Coordinator::new(
                DivergentLoadStore {
                    inner: InMemoryEventLogStore::new(),
                    fail_next_persist: Arc::new(AtomicBool::new(false)),
                },
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(1), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert!(
                divergent
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        ctx.clone(),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            assert!(matches!(
                step_tick_with_store_parity(
                    &mut divergent,
                    Capacity::const_new::<2>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Err(SimError::Oracle(OracleError::StoreSnapshotMismatch { .. }))
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn step_tick_with_store_parity_surfaces_snapshot_mismatch_on_transient_fault() {
        let checked = fan_out_wf_and_ctx().map(|(wf, ctx)| {
            let mut ticks = 0usize;
            let mut recovered = 0usize;
            let divergent_flag = Arc::new(AtomicBool::new(false));
            let mut divergent_fault = Coordinator::new(
                DivergentLoadStore {
                    inner: InMemoryEventLogStore::new(),
                    fail_next_persist: Arc::clone(&divergent_flag),
                },
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(1), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert!(
                divergent_fault
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            divergent_flag.store(true, Ordering::Release);
            assert!(matches!(
                step_tick_with_store_parity(
                    &mut divergent_fault,
                    Capacity::const_new::<2>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Err(SimError::Oracle(OracleError::StoreSnapshotMismatch { .. }))
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn step_tick_with_store_parity_surfaces_capacity_errors() {
        let checked = fan_out_wf_and_ctx().map(|(wf, ctx)| {
            let mut ticks = 0usize;
            let mut recovered = 0usize;
            let mut cap_coord = Coordinator::new(
                FaultyEventLogStore::new(SimSeed(5), Percent::ZERO),
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(5), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert!(
                cap_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        ctx.clone(),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            for _ in 0..16 {
                if cap_coord.view().admission_count() >= 2 {
                    break;
                }
                match cap_coord.tick() {
                    Ok(TickOutcome::Blocked(_)) => {
                        let _ = cap_coord.worker_mut().step_delivery();
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            assert!(cap_coord.view().admission_count() >= 2);
            assert!(matches!(
                step_tick_with_store_parity(
                    &mut cap_coord,
                    Capacity::const_new::<1>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Err(SimError::Oracle(OracleError::CapacityExceeded { .. }))
            ));

            let parity_flag = Arc::new(AtomicBool::new(false));
            let mut parity_coord = Coordinator::new(
                ParityFailOnceStore {
                    inner: InMemoryEventLogStore::new(),
                    fail_next: Arc::clone(&parity_flag),
                },
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(8), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert!(
                parity_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            for _ in 0..16 {
                if parity_coord.view().admission_count() >= 2 {
                    break;
                }
                match parity_coord.tick() {
                    Ok(TickOutcome::Blocked(_)) => {
                        let _ = parity_coord.worker_mut().step_delivery();
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            let _ = parity_coord.worker_mut().step_delivery();
            parity_flag.store(true, Ordering::Release);
            assert_eq!(
                step_tick_with_store_parity(
                    &mut parity_coord,
                    Capacity::const_new::<4>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Ok(None)
            );
            parity_flag.store(true, Ordering::Release);
            assert!(matches!(
                step_tick_with_store_parity(
                    &mut parity_coord,
                    Capacity::const_new::<1>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Err(SimError::Oracle(OracleError::CapacityExceeded { .. }))
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn step_tick_with_store_parity_surfaces_ranked_prefix_violation() {
        let checked = fan_out_wf_and_ctx().map(|(wf, ctx)| {
            let mut ticks = 0usize;
            let mut recovered = 0usize;
            let mut flip_coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(9), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(
                    Capacity::const_new::<1>(),
                    FlipRanker { calls: AtomicUsize::new(0) },
                ),
                ContextStore::new(),
            );
            assert!(
                flip_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            let mut saw_ranked_violation = false;
            for _ in 0..24 {
                match step_tick_with_store_parity(
                    &mut flip_coord,
                    Capacity::const_new::<1>(),
                    &mut ticks,
                    &mut recovered,
                ) {
                    Ok(Some(TickOutcome::Blocked(_))) => {
                        let _ = flip_coord.worker_mut().step_delivery();
                    }
                    Err(SimError::Oracle(OracleError::RankedPrefixViolation { .. })) => {
                        saw_ranked_violation = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            assert!(saw_ranked_violation);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn shared_sim_helpers_surface_load_halt_and_recovery_errors() {
        use crate::store::{
            load_snapshot_for_sim, retry_coord_write, step_sim_worker_or_halt,
            verify_recovered_coord,
        };

        type TestRecoverResult = Result<
            Coordinator<
                String,
                InMemoryEventLogStore,
                InMemoryPatternCatalog<CapabilityId, GuardTag>,
                SimWorker,
                DeterministicEnv,
                CausalFifoRanker,
            >,
            RuntimeError,
        >;

        struct FailingLoadStore;
        impl EventLogStore for FailingLoadStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::ReadFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
                })
            }
            fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
                Ok(())
            }
            fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
                Ok(())
            }
        }

        assert!(matches!(
            load_snapshot_for_sim(&FailingLoadStore),
            Err(SimError::Runtime(RuntimeError::Store(StoreError::Io { .. })))
        ));

        let mut idle_worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
        assert_eq!(
            step_sim_worker_or_halt(&mut idle_worker, TickKind::Idle),
            Err(SimError::SessionDidNotComplete(TickKind::Idle))
        );

        let err_recover: TestRecoverResult = Err(RuntimeError::Store(StoreError::CorruptLog {
            artifact: symbiote_runtime::PersistedArtifactKind::EventLog,
            line: Some(1),
            reason: symbiote_runtime::CorruptLogReason::MalformedJson,
        }));
        assert!(matches!(
            verify_recovered_coord(err_recover, Capacity::const_new::<2>()),
            Err(SimError::Runtime(RuntimeError::Store(_)))
        ));

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            SimWorker::new(SimSeed(2), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let mut recovered = 0usize;
        assert!(matches!(
            retry_coord_write(
                &mut coord,
                Capacity::const_new::<2>(),
                |_| Err::<(), _>(RuntimeError::Kernel(
                    symbiote_kernel::KernelError::SessionNotStarted
                )),
                &mut recovered,
            ),
            Err(SimError::Runtime(_))
        ));
    }

    #[test]
    fn permanent_store_errors_are_not_retried() {
        struct PermanentFailStore {
            inner: InMemoryEventLogStore,
            fail_writes: std::sync::Arc<core::sync::atomic::AtomicBool>,
        }
        impl EventLogStore for PermanentFailStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                self.inner.load_snapshot()
            }
            fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
                if self.fail_writes.load(core::sync::atomic::Ordering::SeqCst) {
                    return Err(StoreError::Poisoned(symbiote_runtime::StoreKind::EventLog));
                }
                self.inner.persist_accepted(event)
            }
            fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
                if self.fail_writes.load(core::sync::atomic::Ordering::SeqCst) {
                    return Err(StoreError::Poisoned(symbiote_runtime::StoreKind::EventLog));
                }
                self.inner.persist_rejected(id, reason)
            }
        }

        let permanent = StoreError::Poisoned(symbiote_runtime::StoreKind::EventLog);
        assert!(!permanent.is_transient());
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            SimWorker::new(SimSeed(2), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let mut recovered = 0usize;
        assert!(matches!(
            crate::store::retry_coord_write(
                &mut coord,
                Capacity::const_new::<2>(),
                |_| Err::<(), _>(RuntimeError::Store(permanent)),
                &mut recovered,
            ),
            Err(SimError::Runtime(RuntimeError::Store(err))) if err == permanent
        ));
        assert_eq!(recovered, 0);

        let wf = sequence(vec![CapabilityId::const_new::<1>()]);
        if let Ok(wf) = wf {
            let fail_writes = std::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
            let mut perm_coord = Coordinator::new(
                PermanentFailStore {
                    inner: InMemoryEventLogStore::new(),
                    fail_writes: std::sync::Arc::clone(&fail_writes),
                },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                SimWorker::new(SimSeed(3), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert!(
                perm_coord
                    .start_session(
                        SessionId::const_new::<91>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            fail_writes.store(true, core::sync::atomic::Ordering::SeqCst);
            let mut ticks = 0usize;
            assert!(matches!(
                crate::store::step_tick_with_store_parity(
                    &mut perm_coord,
                    Capacity::const_new::<2>(),
                    &mut ticks,
                    &mut recovered,
                ),
                Err(SimError::Runtime(RuntimeError::Store(err))) if err == permanent
            ));
            assert_eq!(recovered, 0);
        }
    }

    #[test]
    fn shared_oracle_and_worker_helpers_enforce_predicates() {
        assert_eq!(super::super::ensure_oracle(true, "ok"), Ok(()));
        assert_eq!(
            super::super::ensure_oracle(false, "bad"),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "bad" }))
        );
        assert_eq!(super::super::ensure_snapshot_parity(true, "ok"), Ok(()));
        assert_eq!(
            super::super::ensure_snapshot_parity(false, "bad"),
            Err(SimError::Oracle(OracleError::StoreSnapshotMismatch { detail: "bad" }))
        );
        assert_eq!(super::super::ensure_completed(true), Ok(()));
        assert_eq!(
            super::super::ensure_completed(false),
            Err(SimError::SessionDidNotComplete(TickKind::Idle))
        );
        assert!(super::super::all_true(&[true, true]));
        assert!(!super::super::all_true(&[true, false]));

        let mut idle_worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
        super::super::notify_retried_worker(
            &mut idle_worker,
            &Fact::JobRunning { job: JobId::const_new::<1>(), causes: Vec::new() },
        );
        if let Ok(evidence_event) = EventId::try_new(1, 1) {
            super::super::notify_retried_worker(
                &mut idle_worker,
                &Fact::JobRetried {
                    superseded: JobId::const_new::<1>(),
                    replacement: JobId::const_new::<2>(),
                    evidence_event,
                    causes: Vec::new(),
                },
            );
        }

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            SimWorker::new(SimSeed(2), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let mut recovered = 0usize;
        assert!(matches!(
            super::super::retry_coord_write_with_contexts(
                &mut coord,
                Capacity::const_new::<2>(),
                |_| Err::<(), _>(RuntimeError::Kernel(
                    symbiote_kernel::KernelError::SessionNotStarted
                )),
                &mut recovered,
            ),
            Err(SimError::Runtime(_))
        ));
    }
}

mod record_check {
    use crate::oracle::OracleError;
    use crate::scenario::SimError;
    use crate::store::{finish_oracle, record_check};

    #[test]
    fn preserves_first_failure_label_and_finalizes_clean_or_mismatch() {
        let mut fail = None;
        record_check(&mut fail, true, "ok");
        assert_eq!(finish_oracle(fail), Ok(()));
        record_check(&mut fail, false, "first_fail");
        record_check(&mut fail, false, "second_fail");
        assert_eq!(
            finish_oracle(fail),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "first_fail" }))
        );
    }

    #[test]
    fn classifies_all_tick_outcomes() {
        use symbiote_runtime::{
            BlockedCounts, JobReportSeq, ReportDropCause, TickKind, TickOutcome,
        };
        use symbiote_scheduler::{AdmissionCount, CreatedJobCount};

        use super::sample_accepted;
        use crate::store::{SimTickStep, classify_sim_tick_outcome};

        assert!(matches!(
            classify_sim_tick_outcome(TickOutcome::Completed(Vec::new()), false, None),
            Ok(SimTickStep::Completed(_))
        ));
        if let Some(acc) = sample_accepted(1) {
            assert!(matches!(
                classify_sim_tick_outcome(TickOutcome::Progressed(acc), false, None),
                Ok(SimTickStep::Progressed(_))
            ));
        }
        let drop_cause = ReportDropCause::NumberUsed {
            seq: JobReportSeq::const_new::<1>(),
            other_recorded: false,
        };
        let mut refused = 0usize;
        assert!(matches!(
            classify_sim_tick_outcome(
                TickOutcome::ReportDropped {
                    job: symbiote_kernel::JobId::const_new::<1>(),
                    cause: drop_cause.clone(),
                },
                false,
                Some(&mut refused),
            ),
            Ok(SimTickStep::Continue)
        ));
        assert_eq!(refused, 1);
        assert!(matches!(
            classify_sim_tick_outcome(
                TickOutcome::ReportDropped {
                    job: symbiote_kernel::JobId::const_new::<1>(),
                    cause: drop_cause,
                },
                false,
                None,
            ),
            Ok(SimTickStep::Continue)
        ));
        if let Ok(counts) = BlockedCounts::try_new(
            AdmissionCount::const_new::<1>(),
            CreatedJobCount::const_new::<0>(),
        ) {
            assert!(matches!(
                classify_sim_tick_outcome(TickOutcome::Blocked(counts), false, None),
                Ok(SimTickStep::Blocked(TickKind::Blocked, Some(_)))
            ));
        }
        assert!(matches!(
            classify_sim_tick_outcome(TickOutcome::Idle, true, None),
            Ok(SimTickStep::Blocked(TickKind::Idle, None))
        ));
        assert_eq!(
            classify_sim_tick_outcome(TickOutcome::Idle, false, None).err(),
            Some(SimError::SessionDidNotComplete(TickKind::Idle))
        );
        assert_eq!(
            classify_sim_tick_outcome(TickOutcome::Stuck(Vec::new()), true, None).err(),
            Some(SimError::SessionDidNotComplete(TickKind::Stuck))
        );
    }

    #[test]
    fn drives_ticks_drains_and_verifies_confluence_helpers() {
        use symbiote_runtime::TickKind;

        use crate::store::{
            drain_while_some_dyn, drive_ticks_until_done_dyn, load_and_verify_confluence,
            load_and_verify_confluence_with_contexts,
        };

        let empty_store = symbiote_runtime::InMemoryEventLogStore::new();
        assert!(load_and_verify_confluence(&empty_store, 1, 1).is_ok());
        assert!(
            load_and_verify_confluence_with_contexts(
                &empty_store,
                &symbiote_context::ContextStore::<String>::new(),
                1,
                1,
            )
            .is_ok()
        );

        let mut ticks = 0usize;
        assert_eq!(
            drive_ticks_until_done_dyn(&mut ticks, 4, &mut |t| {
                *t += 1;
                Ok(*t >= 2)
            }),
            Ok(())
        );
        assert_eq!(ticks, 2);
        let mut ticks_exceeded = 0usize;
        assert_eq!(
            drive_ticks_until_done_dyn(&mut ticks_exceeded, 2, &mut |t| {
                *t += 1;
                Ok(false)
            }),
            Err(SimError::TickBudgetExceeded { limit: 2 })
        );
        let mut ticks_err = 0usize;
        assert_eq!(
            drive_ticks_until_done_dyn(&mut ticks_err, 2, &mut |_| {
                Err(SimError::SessionDidNotComplete(TickKind::Idle))
            }),
            Err(SimError::SessionDidNotComplete(TickKind::Idle))
        );

        let mut remaining = 2usize;
        assert_eq!(
            drain_while_some_dyn(&mut || {
                if remaining > 0 {
                    remaining -= 1;
                    Some(Ok(()))
                } else {
                    None
                }
            }),
            Ok(())
        );
        assert_eq!(
            drain_while_some_dyn(&mut || {
                Some(Err(SimError::SessionDidNotComplete(TickKind::Idle)))
            }),
            Err(SimError::SessionDidNotComplete(TickKind::Idle))
        );
    }
}
