#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use symbiote_adapter_cli::CliProviderKind;

use super::{
    EXPECTED_CONCURRENT_CONTEXT, run_concurrent_cli_adapter_chaos, run_concurrent_llm_adapter_chaos,
};
use crate::fault::FaultProfile;
use crate::oracle::OracleError;
use crate::scenario::SimError;

mod run_concurrent_cli_adapter_chaos {
    use super::*;

    #[test]
    fn exercises_parallel_cli_routing_cancel_pending_retries_and_recovery() {
        let expected: Vec<String> =
            EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
            let mut max_in_flight = 0usize;
            let mut total_cancel_retries = 0usize;
            let mut total_cancelled = 0usize;
            let mut total_failed = 0usize;
            let mut total_crashes = 0usize;
            let mut total_blocked = 0usize;

            for seed in 1u64..=16 {
                let res = run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                assert!(res.is_ok(), "concurrent cli seed {seed} failed: {res:?}");
                if let Ok(rep) = res {
                    assert_eq!(rep.final_context_items, expected);
                    assert!(rep.threaded_spawner_verified);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    max_in_flight = max_in_flight.max(rep.peak_in_flight);
                    total_cancel_retries += rep.cancel_retry_faults_injected;
                    total_cancelled += rep.cancelled_jobs;
                    total_failed += rep.failed_jobs;
                    total_crashes += rep.crashes_recovered;
                    total_blocked += rep.blocked_ticks;
                }
            }
            assert!(max_in_flight >= 2, "expected concurrent in-flight CLI jobs");
            assert!(total_cancel_retries > 0);
            assert!(total_cancelled > 0);
            assert!(total_failed > 0);
            assert!(total_crashes > 0);
            assert!(total_blocked > 0);
        }
    }

    #[test]
    fn shared_port_wrapper_forwards_explicit_worker_port_methods() {
        use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
        use symbiote_runtime::{SessionBinding, SessionOriginDigest, WorkerPort};

        let b_a = SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<41>(),
            SessionOriginDigest::from_bytes(b"shared-port-explicit"),
        );
        let ctx = symbiote_context::Context::default();
        let inner =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        let mut port = super::super::SharedPort::new(inner);
        assert_eq!(port.poll_sequenced_report(), None);
        assert_eq!(port.unacknowledged_report_seq(), None);
        assert_eq!(port.session_initial_context(), None);
        assert_eq!(port.verify_session_binding(b_a), Ok(()));
        assert_eq!(port.verify_session_binding_with_context(b_a, &ctx), Ok(()));
        assert_eq!(port.bind_session_with_context(b_a, &ctx), Ok(()));
        assert_eq!(port.verify_session_binding(b_a), Ok(()));
        port.restore_job_report_cursor(
            symbiote_kernel::JobId::const_new::<1>(),
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<1>(),
            ),
        );
        port.deliver_steering_guidance(symbiote_kernel::JobId::const_new::<1>(), &[]);
    }

    #[test]
    fn shared_port_wrapper_forwards_session_binding() {
        use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
        use symbiote_runtime::{SessionBinding, SessionOriginDigest, WorkerPort};

        let b_a = SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<41>(),
            SessionOriginDigest::from_bytes(b"shared-port-a"),
        );
        let b_b = SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<42>(),
            SessionOriginDigest::from_bytes(b"shared-port-b"),
        );
        let inner =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        let mut port = super::super::SharedPort::new(inner);
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.session_binding(), None);
        assert_eq!(port.bind_session(b_a), Ok(()));
        assert_eq!(port.session_binding(), Some(b_a));
        assert_eq!(
            port.bind_session(b_b),
            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
        );
        assert_eq!(port.session_binding(), Some(b_a));

        if let Some(wf) = super::super::build_concurrent_adapter_workflow() {
            let fresh_port = super::super::SharedPort::new(CliWorkerPort::new(
                CliProviderConfig::agy(),
                FakeProcessRunner::new(),
                Vec::new(),
            ));
            let res = super::super::drive_concurrent_loop(
                super::super::ConcLoopConfig {
                    seed: crate::rng::SimSeed(1),
                    profile: FaultProfile::clean(),
                    max_ticks: 1,
                    threaded_spawner_verified: true,
                },
                wf.clone(),
                &fresh_port,
                &mut |_, _, _, _, _| {},
                &|| 0,
            );
            assert_eq!(res, Err(crate::scenario::SimError::TickBudgetExceeded { limit: 1 }));

            let mut proc_handle = super::super::ScriptedProcessHandle {
                polls_remaining: 0,
                cancel_errors_remaining: 0,
                outcome: None,
                killed: false,
            };
            assert_eq!(symbiote_adapter_cli::SpawnedProcess::kill(&mut proc_handle), Ok(()));
            assert!(matches!(
                symbiote_adapter_cli::SpawnedProcess::try_wait(&mut proc_handle),
                Ok(Some(out)) if out.exit == symbiote_adapter_cli::ProcessExit::Signaled
            ));

            let mut http_handle = super::super::ScriptedHttpHandle {
                polls_remaining: 0,
                cancel_errors_remaining: 0,
                outcome: None,
                cancelled: false,
            };
            assert_eq!(symbiote_adapter_llm::SpawnedHttpRequest::cancel(&mut http_handle), Ok(()));
            assert!(matches!(
                symbiote_adapter_llm::SpawnedHttpRequest::try_poll(&mut http_handle),
                Err(symbiote_adapter_llm::TransportError::IoFailed(_))
            ));

            if let Ok(single_wf) = symbiote_atlas::sequence(vec![super::super::CAP_CONC_WORK_A]) {
                for yield_on_block in [false, true] {
                    let mut spawner = super::super::ChaosProcessSpawner::default();
                    spawner.push_handle(super::super::ScriptedProcessHandle {
                        polls_remaining: 2,
                        cancel_errors_remaining: 0,
                        outcome: None,
                        killed: false,
                    });
                    let blocking_port = symbiote_adapter_cli::ConcurrentCliWorkerPort::new(
                        CliProviderConfig::agy(),
                        spawner,
                        Vec::new(),
                    );
                    let timed_out = super::super::drive_simple_coord_to_context(
                        blocking_port,
                        single_wf.clone(),
                        symbiote_context::Context::default(),
                        4,
                        yield_on_block,
                    );
                    assert_eq!(timed_out, None);
                }
            }
        }
    }

    #[test]
    fn scripted_handles_return_errors_and_none_after_exhaustion() {
        use symbiote_adapter_cli::{ProcessError, SpawnedProcess};
        use symbiote_adapter_llm::{SpawnedHttpRequest, TransportError};

        let mut proc_handle = super::super::ScriptedProcessHandle {
            polls_remaining: 0,
            cancel_errors_remaining: 0,
            outcome: Some(Err(ProcessError::IoFailed("scripted wait err".to_owned()))),
            killed: false,
        };
        assert!(matches!(proc_handle.try_wait(), Err(ProcessError::IoFailed(_))));
        assert_eq!(proc_handle.try_wait(), Ok(None));

        let mut http_handle = super::super::ScriptedHttpHandle {
            polls_remaining: 0,
            cancel_errors_remaining: 0,
            outcome: Some(Err(TransportError::IoFailed("scripted poll err".to_owned()))),
            cancelled: false,
        };
        assert!(matches!(http_handle.try_poll(), Err(TransportError::IoFailed(_))));
        assert_eq!(http_handle.try_poll(), Ok(None));
    }

    #[test]
    fn shared_port_forwards_deadline_and_epoch_clock_queries() {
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
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<9>()),
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            Arc::clone(&clock),
            Vec::new(),
        );
        let port = super::super::SharedPort::new(inner);

        let target = symbiote_runtime::JobDeadlineTarget {
            scope: symbiote_kernel::ROOT_SCOPE_ID,
            transition: symbiote_petri::TransitionId::const_new::<1>(),
            capability: symbiote_kernel::CapabilityId::const_new::<1>(),
        };
        assert_eq!(port.current_epoch_millis(), Some(origin));
        assert_eq!(port.next_job_deadline(target), Some(origin.saturating_add_millis(9_000)));
        let _ = clock.advance_millis(2_000);
        let advanced = origin.saturating_add_millis(2_000);
        assert_eq!(port.current_epoch_millis(), Some(advanced));
        assert_eq!(port.next_job_deadline(target), Some(advanced.saturating_add_millis(9_000)));
    }

    #[test]
    fn seeded_concurrent_cli_chaos_persists_identical_deadlines_across_wall_time() {
        let cli_a =
            run_concurrent_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());
        std::thread::sleep(std::time::Duration::from_millis(15));
        let cli_b =
            run_concurrent_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());

        assert!(cli_a.is_ok(), "first concurrent CLI chaos run failed: {cli_a:?}");
        assert!(cli_b.is_ok(), "second concurrent CLI chaos run failed: {cli_b:?}");
        if let (Ok(rep_a), Ok(rep_b)) = (cli_a, cli_b) {
            assert_eq!(rep_a, rep_b);
            assert_ne!(rep_a.submitted_deadlines.len(), 0);
            // Concurrent CLI workflow has both synthetic (None) and CLI (Some) jobs.
            assert!(rep_a.submitted_deadlines.iter().any(Option::is_some));
            assert!(rep_a.submitted_deadlines.iter().any(Option::is_none));
        }
    }
}

mod run_concurrent_llm_adapter_chaos {
    use super::*;

    #[test]
    fn exercises_parallel_http_exchanges_cancel_pending_retries_and_recovery() {
        let expected: Vec<String> =
            EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        let mut max_in_flight = 0usize;
        let mut total_cancel_retries = 0usize;
        let mut total_cancelled = 0usize;
        let mut total_failed = 0usize;
        let mut total_crashes = 0usize;
        let mut total_blocked = 0usize;

        for seed in 1u64..=16 {
            let res = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
            assert!(res.is_ok(), "concurrent llm seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.final_context_items, expected);
                assert!(rep.threaded_spawner_verified);
                assert_eq!(rep.confluence_trials_passed, 8);
                max_in_flight = max_in_flight.max(rep.peak_in_flight);
                total_cancel_retries += rep.cancel_retry_faults_injected;
                total_cancelled += rep.cancelled_jobs;
                total_failed += rep.failed_jobs;
                total_crashes += rep.crashes_recovered;
                total_blocked += rep.blocked_ticks;
            }
        }
        assert!(max_in_flight >= 2, "expected concurrent in-flight HTTP exchanges");
        assert!(total_cancel_retries > 0);
        assert!(total_cancelled > 0);
        assert!(total_failed > 0);
        assert!(total_crashes > 0);
        assert!(total_blocked > 0);
    }

    #[test]
    fn seeded_concurrent_llm_chaos_persists_identical_deadlines_across_wall_time() {
        let llm_a = run_concurrent_llm_adapter_chaos(42, FaultProfile::chaos());
        std::thread::sleep(std::time::Duration::from_millis(15));
        let llm_b = run_concurrent_llm_adapter_chaos(42, FaultProfile::chaos());

        assert!(llm_a.is_ok(), "first concurrent LLM chaos run failed: {llm_a:?}");
        assert!(llm_b.is_ok(), "second concurrent LLM chaos run failed: {llm_b:?}");
        if let (Ok(rep_a), Ok(rep_b)) = (llm_a, llm_b) {
            assert_eq!(rep_a, rep_b);
            assert_ne!(rep_a.submitted_deadlines.len(), 0);
            assert!(rep_a.submitted_deadlines.iter().all(Option::is_some));
        }
    }
}

#[test]
fn shared_port_passes_guidance_on() {
    crate::guidance::assert_passes_guidance_on(super::SharedPort::new);
}

#[test]
fn simple_coord_driver_and_wait_spawned_handle_idle_and_timeout_edges() {
    use symbiote_adapter_cli::{ProcessError, ProcessOutput, SpawnedProcess};
    use symbiote_kernel::{CapabilityId, KernelToken};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{RuntimeError, StoreError, StoreIoErrorKind, StoreIoOp, TickOutcome};

    use super::SimpleCoordOps as _;
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;
    use crate::worker::{CapabilityBehavior, SimWorker};

    struct NeverDoneChild;
    impl SpawnedProcess for NeverDoneChild {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct ErrChild;
    impl SpawnedProcess for ErrChild {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Err(ProcessError::IoFailed("try_wait failed".to_owned()))
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    enum FakeOutcome {
        Err,
        Idle,
        Blocked(symbiote_runtime::BlockedCounts),
    }
    struct FakeSimpleOps {
        mode: FakeOutcome,
    }
    impl super::SimpleCoordOps for FakeSimpleOps {
        fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
            match self.mode {
                FakeOutcome::Err => Err(RuntimeError::Store(StoreError::Io {
                    op: StoreIoOp::ReadFile,
                    kind: StoreIoErrorKind::Other,
                })),
                FakeOutcome::Idle => Ok(TickOutcome::Idle),
                FakeOutcome::Blocked(counts) => Ok(TickOutcome::Blocked(counts)),
            }
        }
        fn first_token_items(&self, _tokens: &[KernelToken]) -> Vec<String> {
            Vec::new()
        }
    }

    // Exercise tick error, Idle early exit, and yield->sleep backoff in drive_simple_coord_loop_dyn.
    let mut err_ops = FakeSimpleOps { mode: FakeOutcome::Err };
    assert_eq!(super::drive_simple_coord_loop_dyn(&mut err_ops, 4, false), None);
    let mut idle_ops = FakeSimpleOps { mode: FakeOutcome::Idle };
    assert_eq!(super::drive_simple_coord_loop_dyn(&mut idle_ops, 4, false), None);
    if let Ok(counts) = symbiote_runtime::BlockedCounts::try_new(
        symbiote_scheduler::AdmissionCount::const_new::<1>(),
        symbiote_scheduler::CreatedJobCount::const_new::<0>(),
    ) {
        let mut blocked_ops = FakeSimpleOps { mode: FakeOutcome::Blocked(counts) };
        assert_eq!(super::drive_simple_coord_loop_dyn(&mut blocked_ops, 34, true), None);
    }
    assert_eq!(idle_ops.first_token_items(&[]), Vec::<String>::new());

    // Guarded workflow whose single branch requires GuardTag(99) stays blocked past max_steps -> None.
    let stuck_wf = symbiote_atlas::guarded_branch(
        CapabilityId::const_new::<1>(),
        vec![(GuardTag::const_new::<99>(), CapabilityId::const_new::<2>())],
        None,
    )
    .ok();
    let init = symbiote_context::Context::try_new(vec!["a".to_owned()]).ok();
    if let Some((wf, init)) = stuck_wf.zip(init) {
        let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
        let _ = worker.register_capability(
            CapabilityId::const_new::<1>(),
            CapabilityBehavior::ok("unmatched").with_outcome(GuardTag::const_new::<77>()),
        );
        assert_eq!(super::drive_simple_coord_to_context(worker, wf, init, 16, false), None);
    }

    let mut never = NeverDoneChild;
    assert!(matches!(
        super::wait_spawned_process_with_limit(&mut never, 34),
        Err(ProcessError::IoFailed(_))
    ));
    drop(never.kill());

    let mut err_child = ErrChild;
    assert!(matches!(
        super::wait_spawned_process_with_limit(&mut err_child, 2),
        Err(ProcessError::IoFailed(_))
    ));
    drop(err_child.kill());
}

#[test]
fn a_failed_process_step_names_itself_and_keeps_a_bounded_text() {
    let seen = "x".repeat(2 * super::MAX_STEP_DETAIL_CHARS);

    let failed = super::process_step(false, "kill", &seen);

    let detail = format!("\"{}", "x".repeat(super::MAX_STEP_DETAIL_CHARS - 1));
    assert_eq!(
        failed,
        Err(SimError::Oracle(OracleError::ProcessStepFailed { step: "kill", detail }))
    );
}
