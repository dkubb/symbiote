#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use symbiote_adapter_cli::CliProviderKind;

use super::{
    EXPECTED_ADAPTER_CONTEXT, run_artifact_store_chaos, run_cli_adapter_chaos,
    run_llm_adapter_chaos,
};
use crate::fault::FaultProfile;

fn expected_context() -> Vec<String> {
    EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

mod run_artifact_store_chaos {
    use super::*;

    #[test]
    fn exercises_all_five_artifact_statuses_and_size_bounds() {
        for seed in 1u64..=16 {
            let rep = run_artifact_store_chaos(seed);
            assert_eq!(
                rep.map(|r| {
                    assert_eq!(r.stored_count, 8);
                    assert_eq!(r.available_hits, 16);
                    assert_eq!(r.transient_faults, 8);
                    assert_eq!(r.missing_faults, 9);
                    assert_eq!(r.invalid_faults, 8);
                    assert_eq!(r.redacted_faults, 8);
                    assert_eq!(r.oversized_rejections, 1);
                }),
                Ok(())
            );
        }
    }
}

mod run_cli_adapter_chaos {
    use super::*;

    #[test]
    fn fuzzes_agy_and_codex_under_live_coordinator_and_recovery_loops() {
        for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
            let mut total_val = 0usize;
            let mut total_cap = 0usize;
            let mut total_cancel = 0usize;
            let mut total_crashes = 0usize;
            let mut total_blocked = 0usize;
            for seed in 1u64..=24 {
                let rep = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                assert_eq!(
                    rep.map(|r| {
                        assert_eq!(r.splices_admitted, 1);
                        assert_eq!(r.final_context_items, expected_context());
                        assert_eq!(r.confluence_trials_passed, 8);
                        total_val += r.validation_failures;
                        total_cap += r.capability_failures;
                        total_cancel += r.cancelled_jobs;
                        total_crashes += r.crashes_recovered;
                        total_blocked += r.blocked_ticks;
                    }),
                    Ok(())
                );
            }
            assert!(total_val > 0);
            assert!(total_cap > 0);
            assert!(total_cancel > 0);
            assert!(total_crashes > 0);
            assert!(total_blocked > 0);

            // Clean profile disables empty-poll delays and completes with zero Blocked ticks.
            assert_eq!(
                run_cli_adapter_chaos(1, provider, FaultProfile::clean())
                    .map(|r| (r.blocked_ticks, r.final_context_items)),
                Ok((0, expected_context()))
            );
        }
    }
}

mod run_llm_adapter_chaos {
    use super::*;

    #[test]
    fn fuzzes_openresponses_http_refusals_reasoning_splices_and_cancels() {
        let mut total_val = 0usize;
        let mut total_cap = 0usize;
        let mut total_timeout = 0usize;
        let mut total_cancel = 0usize;
        let mut total_crashes = 0usize;
        let mut total_blocked = 0usize;
        for seed in 1u64..=30 {
            let rep = run_llm_adapter_chaos(seed, FaultProfile::chaos());
            assert_eq!(
                rep.map(|r| {
                    assert_eq!(r.splices_admitted, 1);
                    assert_eq!(r.final_context_items, expected_context());
                    assert_eq!(r.confluence_trials_passed, 8);
                    total_val += r.validation_failures;
                    total_cap += r.capability_failures;
                    total_timeout += r.timeout_failures;
                    total_cancel += r.cancelled_jobs;
                    total_crashes += r.crashes_recovered;
                    total_blocked += r.blocked_ticks;
                }),
                Ok(())
            );
        }
        assert!(total_val > 0);
        assert!(total_cap > 0);
        assert!(total_timeout > 0);
        assert!(total_cancel > 0);
        assert!(total_crashes > 0);
        assert!(total_blocked > 0);
    }

    /// Deterministic regression test for `T-BUG-CANCEL-CONFLUENCE`:
    /// `Coordinator::request_cancel` while `JobPhase::Submitted` followed by
    /// `WorkerReport::Started` replays confluently across randomized causal
    /// linearizations without `KernelError::ReplayLogMismatch`.
    #[test]
    fn submitted_phase_cancel_replays_confluently_across_concurrent_job_running() {
        use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
        use symbiote_atlas::{InMemoryPatternCatalog, sequence};
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{JobId, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore,
        };
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use crate::oracle::verify_replay_confluence;

        let wf = sequence(vec![crate::CAP_ADAPTER_PLAN]).ok();
        let ctx = Context::try_new(vec!["goal".to_owned()]).ok();
        let checked = wf.zip(ctx).map(|(wf, ctx)| {
            let port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                port,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert!(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            // CreateJob, then SubmitJob -> Job is now JobPhase::Submitted.
            assert!(coord.tick().is_ok());
            assert!(coord.tick().is_ok());
            // Issue request_cancel while still Submitted (before Started is polled).
            assert!(coord.request_cancel(JobId::const_new::<1>()).is_ok());
            // Poll Started -> CancelAcknowledged -> Failed(Cancelled).
            assert!(coord.tick().is_ok());
            assert!(coord.tick().is_ok());
            assert!(coord.tick().is_ok());
            assert_eq!(coord.worker().runner().recorded(), []);

            let snapshot = coord.store().load_snapshot();
            assert!(snapshot.is_ok());
            if let Ok(snap) = snapshot {
                assert_eq!(verify_replay_confluence(&snap, 1, 16).map(|r| r.trials_passed), Ok(16));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn finalize_adapter_report_propagates_snapshot_load_error() {
        use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::ContextStore;
        use symbiote_event_log::{Accepted, EventId};
        use symbiote_kernel::Fact;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError,
            StoreError,
        };
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use super::super::{AdapterLoopStats, SharedWorker, finalize_adapter_report_dyn};
        use crate::rng::SimSeed;
        use crate::scenario::SimError;

        struct FailingSnapshotStore;

        impl EventLogStore for FailingSnapshotStore {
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

        let port =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        let coord = Coordinator::new(
            FailingSnapshotStore,
            InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>::new(
            ),
            SharedWorker::new(port),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let res = finalize_adapter_report_dyn(
            SimSeed(1),
            &AdapterLoopStats { ticks: 1, ..AdapterLoopStats::default() },
            0,
            coord.store(),
            coord.view(),
            coord.artifacts(),
            coord.contexts(),
            &[],
        );
        assert_eq!(
            res,
            Err(SimError::Runtime(RuntimeError::Store(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::ReadFile,
                kind: symbiote_runtime::StoreIoErrorKind::Other,
            })))
        );
    }

    #[derive(Default)]
    struct SpyDurableWorker {
        session: symbiote_runtime::WorkerSessionSlot,
        reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
        unacked: Option<symbiote_runtime::WorkerReport<String>>,
        poll_report_calls: usize,
        poll_durable_calls: usize,
        ack_calls: usize,
    }

    impl symbiote_runtime::WorkerPort<String> for SpyDurableWorker {
        fn dispatch(
            &mut self,
            _job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            Ok(())
        }

        fn send_cancel(
            &mut self,
            _job: symbiote_kernel::JobId,
            _signal: symbiote_runtime::CancelSignal,
        ) {
        }

        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.poll_report_calls += 1;
            self.unacked.take().or_else(|| self.reports.pop_front())
        }

        fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.poll_durable_calls += 1;
            if let Some(report) = self.unacked.as_ref() {
                return Some(report.clone());
            }
            let next = self.reports.pop_front()?;
            self.unacked = Some(next.clone());
            Some(next)
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, job: symbiote_kernel::JobId) {
            self.ack_calls += 1;
            if self.unacked.as_ref().is_some_and(|rep| rep.job_id() == job) {
                self.unacked = None;
            }
        }

        fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.unacked.clone()
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }

        fn job_ownership(
            &self,
            job: symbiote_kernel::JobId,
        ) -> symbiote_runtime::WorkerJobOwnership {
            if self.unacked.as_ref().is_some_and(|rep| rep.job_id() == job)
                || self.reports.iter().any(|rep| rep.job_id() == job)
            {
                symbiote_runtime::WorkerJobOwnership::Owned
            } else {
                symbiote_runtime::WorkerJobOwnership::Unknown
            }
        }

        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            self.session.binding()
        }

        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::retention_state_from_unacknowledged(self.unacked.is_some())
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
            self.session
                .bind_or_verify(binding)
                .map_err(symbiote_runtime::WorkerSessionError::AlreadyBound)
        }

        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: symbiote_kernel::JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: symbiote_kernel::JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    #[derive(Default)]
    struct NonRetainingWorker {
        reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
    }

    impl symbiote_runtime::WorkerPort<String> for NonRetainingWorker {
        fn dispatch(
            &mut self,
            _job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            Ok(())
        }

        fn send_cancel(
            &mut self,
            _job: symbiote_kernel::JobId,
            _signal: symbiote_runtime::CancelSignal,
        ) {
        }

        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.poll_report()
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, _job: symbiote_kernel::JobId) {}

        fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }

        fn job_ownership(
            &self,
            _job: symbiote_kernel::JobId,
        ) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Unknown
        }

        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }

        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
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
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: symbiote_kernel::JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: symbiote_kernel::JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    #[test]
    fn delayed_shared_worker_delegates_durable_polling_without_masking_retention() {
        use symbiote_kernel::JobId;
        use symbiote_runtime::{WorkerJobOwnership, WorkerPort, WorkerReport};

        use super::super::{DelayedSharedWorker, SharedWorker};

        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let r1 = WorkerReport::Started { job: j1 };
        let r2 = WorkerReport::Started { job: j2 };

        // 1. Retaining inner adapter: DelayedSharedWorker must delegate through
        //    poll_durable_report and acknowledge_report (zero destructive poll_report calls).
        let mut spy = SpyDurableWorker::default();
        spy.reports.push_back(r1.clone());
        spy.reports.push_back(r2.clone());
        let shared = SharedWorker::new(spy);
        let mut delayed = DelayedSharedWorker::new(shared.clone(), 42, true);

        let mut first = None;
        for _ in 0..4 {
            assert_eq!(delayed.job_ownership(j1), WorkerJobOwnership::Owned);
            if let Some(rep) = delayed.poll_durable_report() {
                first = Some(rep);
                break;
            }
        }
        assert_eq!(first, Some(r1.clone()));
        assert_eq!(delayed.poll_durable_report(), Some(r1.clone()));
        // Mismatched acknowledge leaves r1 retained.
        delayed.acknowledge_report(j2);
        assert_eq!(delayed.poll_durable_report(), Some(r1));
        // Matching acknowledge clears inner retention and advances to r2.
        delayed.acknowledge_report(j1);
        assert_eq!(delayed.job_ownership(j1), WorkerJobOwnership::Unknown);
        let mut second = None;
        for _ in 0..4 {
            if let Some(rep) = delayed.poll_report() {
                second = Some(rep);
                break;
            }
        }
        assert_eq!(second, Some(r2));
        assert_eq!(shared.0.borrow().poll_report_calls, 0);
        assert!(shared.0.borrow().poll_durable_calls >= 4);
        assert!(shared.0.borrow().ack_calls >= 3);

        // 2. Non-retaining inner adapter: DelayedSharedWorker must NOT mask lost retention
        //    and must resynchronize DelayGate::Exposed when inner advances or drains.
        let mut non_retaining = NonRetainingWorker::default();
        non_retaining.reports.push_back(WorkerReport::Started { job: j1 });
        non_retaining.reports.push_back(WorkerReport::Started { job: j2 });
        let mut nr_delayed = DelayedSharedWorker::new(SharedWorker::new(non_retaining), 1, false);
        assert_eq!(nr_delayed.job_ownership(j1), WorkerJobOwnership::Unknown);
        assert_eq!(nr_delayed.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        // Without inner retention, polling again advances to j2 (Exposed(j2)) then None (Idle).
        assert_eq!(nr_delayed.poll_durable_report(), Some(WorkerReport::Started { job: j2 }));
        assert_eq!(nr_delayed.poll_durable_report(), None);
        assert_eq!(nr_delayed.delay.borrow().gate, super::super::DelayGate::Idle);
        assert_eq!(nr_delayed.job_ownership(j1), WorkerJobOwnership::Unknown);
    }

    #[test]
    fn shared_and_delayed_wrappers_forward_session_binding_without_dropping_guard() {
        use symbiote_runtime::{SessionBinding, SessionOriginDigest, WorkerPort};

        let b_a = SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<41>(),
            SessionOriginDigest::from_bytes(b"wrap-a"),
        );
        let b_b = SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<42>(),
            SessionOriginDigest::from_bytes(b"wrap-b"),
        );

        let shared = super::super::SharedWorker::new(SpyDurableWorker::default());
        let mut delayed = super::super::DelayedSharedWorker::new(shared.clone(), 9, true);
        assert_eq!(shared.session_binding(), None);
        assert_eq!(delayed.session_binding(), None);
        assert_eq!(delayed.bind_session(b_a), Ok(()));
        assert_eq!(shared.session_binding(), Some(b_a));
        assert_eq!(delayed.session_binding(), Some(b_a));
        assert_eq!(
            delayed.bind_session(b_b),
            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
        );
        let mut shared_mut = shared;
        assert_eq!(
            shared_mut.bind_session(b_b),
            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
        );
        assert_eq!(shared_mut.session_binding(), Some(b_a));
    }

    #[test]
    fn shared_and_delayed_wrappers_forward_deadline_and_epoch_clock_queries() {
        use std::sync::Arc;

        use symbiote_adapter_cli::{
            CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort, FakeProcessRunner,
            ThreadedProcessSpawner,
        };
        use symbiote_kernel::EpochMillis;
        use symbiote_runtime::{ManualClock, MonotonicInstant, WorkerPort};

        let origin = EpochMillis::from_millis(1_700_000_000_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let inner = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<7>()),
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            Arc::clone(&clock),
            Vec::new(),
        );
        let shared = super::super::SharedWorker::new(inner);
        let delayed = super::super::DelayedSharedWorker::new(shared.clone(), 42, true);

        let target = symbiote_runtime::JobDeadlineTarget {
            scope: symbiote_kernel::ROOT_SCOPE_ID,
            transition: symbiote_petri::TransitionId::const_new::<1>(),
            capability: symbiote_kernel::CapabilityId::const_new::<1>(),
        };
        assert_eq!(shared.current_epoch_millis(), Some(origin));
        assert_eq!(delayed.current_epoch_millis(), Some(origin));
        assert_eq!(shared.next_job_deadline(target), Some(origin.saturating_add_millis(7_000)));
        assert_eq!(delayed.next_job_deadline(target), Some(origin.saturating_add_millis(7_000)));

        let _ = clock.advance_millis(1_500);
        let advanced = origin.saturating_add_millis(1_500);
        assert_eq!(shared.current_epoch_millis(), Some(advanced));
        assert_eq!(delayed.current_epoch_millis(), Some(advanced));
        assert_eq!(shared.next_job_deadline(target), Some(advanced.saturating_add_millis(7_000)));
        assert_eq!(delayed.next_job_deadline(target), Some(advanced.saturating_add_millis(7_000)));
    }

    #[test]
    fn seeded_cli_and_llm_chaos_persist_identical_job_submitted_deadlines_across_wall_time() {
        let cli_a = run_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());
        let llm_a = run_llm_adapter_chaos(42, FaultProfile::chaos());
        std::thread::sleep(std::time::Duration::from_millis(15));
        let cli_b = run_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());
        let llm_b = run_llm_adapter_chaos(42, FaultProfile::chaos());

        assert!(cli_a.is_ok(), "first CLI chaos run failed: {cli_a:?}");
        assert!(cli_b.is_ok(), "second CLI chaos run failed: {cli_b:?}");
        assert!(llm_a.is_ok(), "first LLM chaos run failed: {llm_a:?}");
        assert!(llm_b.is_ok(), "second LLM chaos run failed: {llm_b:?}");
        if let (Ok(rep_a), Ok(rep_b)) = (cli_a, cli_b) {
            assert_eq!(rep_a, rep_b);
            assert_ne!(rep_a.submitted_deadlines.len(), 0);
            assert!(rep_a.submitted_deadlines.iter().all(Option::is_some));
        }
        if let (Ok(rep_a), Ok(rep_b)) = (llm_a, llm_b) {
            assert_eq!(rep_a, rep_b);
            assert_ne!(rep_a.submitted_deadlines.len(), 0);
            assert!(rep_a.submitted_deadlines.iter().all(Option::is_some));
        }
    }

    #[test]
    fn shared_worker_poll_report_mismatched_ack_and_tick_budget_exceeded() {
        use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
        use symbiote_kernel::JobId;
        use symbiote_runtime::WorkerPort;

        use super::super::{
            AdapterLoopConfig, DelayedSharedWorker, SharedWorker, build_adapter_chaos_workflow,
            drive_adapter_loop,
        };
        use crate::rng::SimSeed;
        use crate::scenario::SimError;

        let inner =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        let mut shared = SharedWorker::new(inner);
        assert_eq!(shared.poll_report(), None);
        assert_eq!(shared.poll_sequenced_report(), None);
        assert_eq!(shared.unacknowledged_report_seq(), None);
        let binding = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"shared-worker"),
        );
        let ctx = symbiote_context::Context::default();
        assert_eq!(shared.session_initial_context(), None);
        assert_eq!(shared.verify_session_binding(binding), Ok(()));
        assert_eq!(shared.verify_session_binding_with_context(binding, &ctx), Ok(()));
        assert_eq!(shared.bind_session_with_context(binding, &ctx), Ok(()));
        shared.restore_job_report_cursor(
            JobId::const_new::<1>(),
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<1>(),
            ),
        );
        shared.deliver_steering_guidance(JobId::const_new::<1>(), &[]);

        let mut delayed = DelayedSharedWorker::new(shared.clone(), 7, false);
        delayed.acknowledge_report(JobId::const_new::<99>());
        assert_eq!(delayed.poll_sequenced_report(), None);
        assert_eq!(delayed.unacknowledged_report_seq(), None);
        assert_eq!(delayed.session_initial_context(), None);
        assert_eq!(delayed.verify_session_binding(binding), Ok(()));
        assert_eq!(delayed.verify_session_binding_with_context(binding, &ctx), Ok(()));
        assert_eq!(delayed.bind_session_with_context(binding, &ctx), Ok(()));
        delayed.restore_job_report_cursor(
            JobId::const_new::<1>(),
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<1>(),
            ),
        );
        delayed.deliver_steering_guidance(JobId::const_new::<1>(), &[]);

        let fresh_shared = SharedWorker::new(CliWorkerPort::new(
            CliProviderConfig::agy(),
            FakeProcessRunner::new(),
            Vec::new(),
        ));
        if let Some(wf) = build_adapter_chaos_workflow() {
            let res = drive_adapter_loop(
                AdapterLoopConfig {
                    seed: SimSeed(1),
                    rng_seed: 1,
                    profile: FaultProfile::clean(),
                    max_ticks: 1,
                },
                wf,
                &fresh_shared,
                |_, _, _, _| {},
                || 0,
            );
            assert_eq!(res, Err(SimError::TickBudgetExceeded { limit: 1 }));
        }
    }
}

#[test]
fn shared_and_delayed_wrappers_pass_guidance_on() {
    use super::{DelayedSharedWorker, SharedWorker};
    use crate::guidance::assert_passes_guidance_on;

    assert_passes_guidance_on(SharedWorker::new);
    assert_passes_guidance_on(|probe| DelayedSharedWorker::new(SharedWorker::new(probe), 1, true));
}

#[test]
fn record_artifact_fault_lookup_rejects_mismatched_status_and_lookup() {
    use symbiote_runtime::{ArtifactLookup, ArtifactStatus, TickKind};

    use super::{ArtifactChaosReport, record_artifact_fault_lookup};
    use crate::rng::SimSeed;
    use crate::scenario::SimError;

    let mut report = ArtifactChaosReport {
        seed: SimSeed(1),
        stored_count: 0,
        available_hits: 0,
        transient_faults: 0,
        missing_faults: 0,
        invalid_faults: 0,
        redacted_faults: 0,
        oversized_rejections: 0,
    };
    assert_eq!(
        record_artifact_fault_lookup(
            ArtifactStatus::Available,
            ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
            b"abc",
            &mut report,
        ),
        Err(SimError::SessionDidNotComplete(TickKind::Idle))
    );
    assert_eq!(
        record_artifact_fault_lookup(
            ArtifactStatus::Redacted,
            ArtifactLookup::Available(b"abc".to_vec()),
            b"abc",
            &mut report,
        ),
        Err(SimError::SessionDidNotComplete(TickKind::Idle))
    );
}
