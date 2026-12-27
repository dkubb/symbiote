mod concurrent_cli_worker_port {
    use std::collections::VecDeque;

    use symbiote_adapter_cli::{
        CliFailureClass, CliFailureDiagnostic, CliProviderConfig, CliTimeoutSecs, CommandSpec,
        ConcurrentCliWorkerPort, LivenessTimeoutSecs, ProcessError, ProcessExit, ProcessOutput,
        ProcessSpawner, SpawnedProcess,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, ManualClock, WorkerPort as _, WorkerReport};

    struct PostExitLivenessHandle {
        results: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
        awaiting_post_exit: bool,
    }

    impl SpawnedProcess for PostExitLivenessHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            self.results.pop_front().unwrap_or(Ok(None))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }

        fn observed_output_bytes(&self) -> u64 {
            64
        }

        fn is_awaiting_post_exit_confirmation(&self) -> bool {
            self.awaiting_post_exit
        }
    }

    struct PostExitLivenessSpawner(VecDeque<PostExitLivenessHandle>);

    impl ProcessSpawner for PostExitLivenessSpawner {
        type Handle = PostExitLivenessHandle;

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

            #[test]
            fn post_exit_confirmation_skips_liveness_timeout_while_enforcing_deadline() {
                let ok_json = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"post-exit-ok\"],\"expansion\":null}"}"#;
                let cfg = CliProviderConfig::agy()
                    .with_timeout_secs(CliTimeoutSecs::const_new::<10>())
                    .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<2>()));
                let mut worker = ConcurrentCliWorkerPort::with_clock(
                    cfg,
                    PostExitLivenessSpawner(VecDeque::from([
                        PostExitLivenessHandle {
                            results: VecDeque::from([
                                Ok(None),
                                Ok(None),
                                Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, ok_json, ""))),
                            ]),
                            awaiting_post_exit: true,
                        },
                        PostExitLivenessHandle {
                            results: VecDeque::from([Ok(None)]),
                            awaiting_post_exit: true,
                        },
                    ])),
                    ManualClock::new(),
                    Vec::new(),
                );

                let j1 = JobId::const_new::<1>();
                assert_eq!(worker.dispatch(make_dispatched_job(j1)), Ok(()));
                assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j1 }));
                assert_eq!(worker.poll_report(), None);
                let _ = worker.clock().advance_millis(5_000);
                // Past 2s liveness limit, still < 10s absolute deadline -> must NOT trigger LivenessTimedOut.
                assert_eq!(worker.poll_report(), None);
                assert!(matches!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded { job, .. }) if job == j1
                ));

                // Absolute 10s deadline still applies while awaiting post-exit confirmation.
                let j2 = JobId::const_new::<2>();
                assert_eq!(worker.dispatch(make_dispatched_job(j2)), Ok(()));
                assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j2 }));
                let _ = worker.clock().advance_millis(10_000);
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
                );
                assert_eq!(
                    worker.failure_diagnostic(j2).map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::TimedOut)
                );
            }
        }
    }
}
