use proptest::prelude::*;
use symbiote_adapter_cli::CliProviderKind;

use super::{run_concurrent_cli_adapter_chaos, run_concurrent_llm_adapter_chaos};
use crate::fault::FaultProfile;
use crate::oracle::OracleError;
use crate::scenario::SimError;

mod run_concurrent_cli_adapter_chaos {
    use symbiote_runtime::{RuntimeError, TickOutcome};

    use super::*;

    struct StubSimple {
        outcome: Option<Result<TickOutcome, RuntimeError>>,
        always_blocked: bool,
    }

    impl super::super::SimpleCoordOps for StubSimple {
        fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
            if self.always_blocked {
                let counts = symbiote_scheduler::BlockedCounts::try_new(
                    symbiote_scheduler::AdmissionCount::const_new::<1>(),
                    symbiote_scheduler::CreatedJobCount::const_new::<0>(),
                )
                .ok();
                if let Some(counts) = counts {
                    return Ok(TickOutcome::Blocked(counts));
                }
                Ok(TickOutcome::Idle)
            } else {
                self.outcome.take().unwrap_or(Ok(TickOutcome::Idle))
            }
        }
        fn first_token_items(&self, _tokens: &[symbiote_kernel::KernelToken]) -> Vec<String> {
            Vec::new()
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn concurrent_cli_is_seed_deterministic(
            seed in 0u64..100_000,
            use_codex in any::<bool>(),
        ) {
            use symbiote_adapter_cli::{
                CliProviderConfig, ConcurrentCliWorkerPort, ProcessError, ProcessExit,
                ProcessOutput, SpawnedProcess as _,
            };
            use symbiote_adapter_llm::{SpawnedHttpRequest as _, TransportError};
            use symbiote_kernel::SessionId;
            use symbiote_runtime::{
                SessionBinding, SessionOriginDigest, WorkerPort as _,
            };

            let provider = if use_codex {
                CliProviderKind::Codex
            } else {
                CliProviderKind::Agy
            };
            // Alternate `seed % 10 == 1` (lifecycle smoke enabled) and `seed % 10 == 2` (skipped).
            let effective_seed = seed.wrapping_mul(10) + if use_codex { 1 } else { 2 };
            let first = run_concurrent_cli_adapter_chaos(effective_seed, provider, FaultProfile::chaos());
            let second = run_concurrent_cli_adapter_chaos(effective_seed, provider, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());

            // SharedPort direct WorkerPort forwarding methods.
            let inner = ConcurrentCliWorkerPort::new(
                CliProviderConfig::codex(),
                super::super::ChaosProcessSpawner::default(),
                Vec::new(),
            );
            let mut shared = super::super::SharedPort::new(inner);
            let binding =
                SessionBinding::new(SessionId::const_new::<1>(), SessionOriginDigest::from_u128(1));
            prop_assert!(shared.bind_session(binding).is_ok());
            prop_assert!(shared.verify_session_binding(binding).is_ok());
            prop_assert_eq!(shared.session_initial_context(), None);
            prop_assert_eq!(shared.poll_report(), None);
            prop_assert_eq!(shared.poll_durable_report(), None);
            prop_assert_eq!(shared.poll_sequenced_report(), None);
            prop_assert_eq!(shared.unacknowledged_report(), None);
            prop_assert_eq!(shared.unacknowledged_report_seq(), None);
            let sample = crate::guidance::job();
            drop(shared.producer_provenance(&sample));
            shared.deliver_steering_guidance(sample.job_id, &[]);
            drop(shared.dispatch(sample));

            // ScriptedProcessHandle killed + empty outcome; ScriptedHttpHandle empty outcome.
            let mut proc_h = super::super::ScriptedProcessHandle {
                polls_remaining: 0,
                cancel_errors_remaining: 0,
                outcome: None,
                killed: false,
            };
            prop_assert_eq!(proc_h.try_wait(), Ok(None));
            prop_assert!(proc_h.kill().is_ok());
            prop_assert_eq!(
                proc_h.try_wait(),
                Ok(Some(ProcessOutput::new(
                    ProcessExit::Signaled,
                    String::new(),
                    "killed".to_owned(),
                ))),
            );
            let mut http_h = super::super::ScriptedHttpHandle {
                polls_remaining: 0,
                cancel_errors_remaining: 0,
                outcome: None,
                cancelled: false,
            };
            prop_assert_eq!(http_h.try_poll(), Ok(None));
            prop_assert!(http_h.cancel().is_ok());
            prop_assert!(matches!(http_h.try_poll(), Err(TransportError::IoFailed(_))));

            // wait_spawned_process_with_limit sleep branch (>=32), timeout Err, and try_wait Err propagation.
            let mut stalling = super::super::ScriptedProcessHandle {
                polls_remaining: 40,
                cancel_errors_remaining: 0,
                outcome: None,
                killed: false,
            };
            let timed_out = super::super::wait_spawned_process_with_limit(&mut stalling, 34);
            let is_io_timeout = matches!(timed_out, Err(ProcessError::IoFailed(_)));
            prop_assert!(is_io_timeout);
            let mut failing_proc = super::super::ScriptedProcessHandle {
                polls_remaining: 0,
                cancel_errors_remaining: 0,
                outcome: Some(Err(ProcessError::IoFailed("try-wait-err".to_owned()))),
                killed: false,
            };
            let wait_err = super::super::wait_spawned_process_with_limit(&mut failing_proc, 4);
            let is_try_wait_err = matches!(wait_err, Err(ProcessError::IoFailed(_)));
            prop_assert!(is_try_wait_err);

            // drive_simple_coord_loop_dyn Blocked yield/sleep, tick Err -> None, Stuck/Idle -> None, and max_steps exhaustion -> None.
            let mut err_stub = StubSimple {
                outcome: Some(Err(RuntimeError::EventLogCapacityExceeded)),
                always_blocked: false,
            };
            prop_assert_eq!(super::super::drive_simple_coord_loop_dyn(&mut err_stub, 4, false), None);
            let mut idle_stub = StubSimple { outcome: Some(Ok(TickOutcome::Idle)), always_blocked: false };
            prop_assert_eq!(super::super::drive_simple_coord_loop_dyn(&mut idle_stub, 4, false), None);
            let mut blocked_stub = StubSimple { outcome: None, always_blocked: true };
            prop_assert_eq!(super::super::drive_simple_coord_loop_dyn(&mut blocked_stub, 34, true), None);
        }
    }
}

mod run_concurrent_llm_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn concurrent_llm_is_seed_deterministic(seed in any::<u64>()) {
            let first = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
            let second = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
        }
    }
}

proptest! {
    #[test]
    fn a_process_step_fails_only_when_it_is_not_ok(ok in any::<bool>(), seen in ".{0,1100}") {
        let result = super::process_step(ok, "step", &seen);

        let detail = format!("{seen:?}").chars().take(super::MAX_STEP_DETAIL_CHARS).collect();
        let failed = Err(SimError::Oracle(OracleError::ProcessStepFailed { step: "step", detail }));
        prop_assert_eq!(result, if ok { Ok(()) } else { failed });
    }
}
