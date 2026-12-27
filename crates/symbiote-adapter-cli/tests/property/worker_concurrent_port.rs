mod concurrent_cli_worker_port {
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        CliFailureClass, CliFailureDiagnostic, CliProviderConfig, CliTimeoutSecs, CommandSpec,
        ConcurrentCliWorkerPort, LivenessTimeoutSecs, ProcessError, ProcessExit, ProcessOutput,
        ProcessSpawner, SpawnedProcess,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, ManualClock, WorkerPort as _, WorkerReport};

    struct PropPostExitHandle {
        results: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
        awaiting_post_exit: bool,
    }

    impl SpawnedProcess for PropPostExitHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            self.results.pop_front().unwrap_or(Ok(None))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }

        fn observed_output_bytes(&self) -> u64 {
            32
        }

        fn is_awaiting_post_exit_confirmation(&self) -> bool {
            self.awaiting_post_exit
        }
    }

    struct PropPostExitSpawner(VecDeque<PropPostExitHandle>);

    impl ProcessSpawner for PropPostExitSpawner {
        type Handle = PropPostExitHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
        }
    }

    fn make_dispatched_job(job_id: JobId) -> DispatchedJob<String> {
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        }
    }

    mod worker_port {
        use super::*;

        mod poll_report {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn skips_liveness_timeout_during_post_exit_confirmation_but_enforces_deadline(
                    wait_ms in 2_000u64..9_000u64,
                ) {
                    let ok_json = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"ok\"],\"expansion\":null}"}"#;
                    let cfg = CliProviderConfig::agy()
                        .with_timeout_secs(CliTimeoutSecs::const_new::<10>())
                        .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<2>()));
                    let mut worker = ConcurrentCliWorkerPort::with_clock(
                        cfg,
                        PropPostExitSpawner(VecDeque::from([
                            PropPostExitHandle {
                                results: VecDeque::from([
                                    Ok(None),
                                    Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, ok_json, ""))),
                                ]),
                                awaiting_post_exit: true,
                            },
                            PropPostExitHandle {
                                results: VecDeque::from([Ok(None)]),
                                awaiting_post_exit: true,
                            },
                        ])),
                        ManualClock::new(),
                        Vec::new(),
                    );

                    let j1 = JobId::const_new::<1>();
                    prop_assert_eq!(worker.dispatch(make_dispatched_job(j1)), Ok(()));
                    prop_assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j1 }));
                    let _ = worker.clock().advance_millis(wait_ms);
                    prop_assert_eq!(worker.poll_report(), None);
                    prop_assert!(
                        matches!(worker.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j1),
                        "post-exit confirmation preserves answer past liveness limit"
                    );

                    let j2 = JobId::const_new::<2>();
                    prop_assert_eq!(worker.dispatch(make_dispatched_job(j2)), Ok(()));
                    prop_assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j2 }));
                    let _ = worker.clock().advance_millis(10_000);
                    prop_assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
                    );
                    prop_assert_eq!(
                        worker.failure_diagnostic(j2).map(CliFailureDiagnostic::class),
                        Some(CliFailureClass::TimedOut)
                    );
                }
            }
        }
    }
}
