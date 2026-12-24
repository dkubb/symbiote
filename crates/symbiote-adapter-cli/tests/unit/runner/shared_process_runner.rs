use std::sync::atomic::AtomicBool;

use super::super::SharedProcessRunner;
use super::*;

struct CappedFakeRunner {
    ceiling: Option<CliTimeoutSecs>,
    inner: FakeProcessRunner,
}

impl ProcessRunner for CappedFakeRunner {
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.ceiling
    }

    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.inner.run(spec)
    }
}

mod new {
    use super::*;

    #[test]
    fn captures_immutable_ceiling_lock_free_while_mutex_is_held() {
        let ceiling = CliTimeoutSecs::const_new::<2>();
        let shared = SharedProcessRunner::new(CappedFakeRunner {
            ceiling: Some(ceiling),
            inner: FakeProcessRunner::new(),
        });
        let clone = shared.clone();
        assert_eq!(shared.inspect(|_| clone.max_timeout()), Ok(Some(ceiling)));
        assert_eq!(clone.max_timeout(), Some(ceiling));
    }
}

mod inspect {
    use super::*;

    #[test]
    fn reads_inner_state_without_exposing_mutable_access() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("one");
        let shared = SharedProcessRunner::new(fake);
        assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(1));
    }
}

mod clone {
    use super::*;

    #[test]
    fn clones_share_inner_state_and_immutable_ceiling() {
        let ceiling = CliTimeoutSecs::const_new::<3>();
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("shared-out");
        let shared =
            SharedProcessRunner::new(CappedFakeRunner { ceiling: Some(ceiling), inner: fake });
        let mut cloned = shared.clone();
        assert_eq!(cloned.max_timeout(), Some(ceiling));
        let checked = sample_spec("shared-clone", &[], "").map(|spec| {
            assert!(cloned.run(&spec).is_ok());
        });
        assert_eq!(checked, Some(()));
        assert_eq!(shared.inspect(|r| r.inner.recorded().len()), Ok(1));
    }
}

mod process_runner {
    use super::*;

    mod max_timeout {
        use super::*;

        #[test]
        fn returns_immutable_ceiling_captured_at_construction() {
            let ceiling = CliTimeoutSecs::const_new::<4>();
            let shared = SharedProcessRunner::new(CappedFakeRunner {
                ceiling: Some(ceiling),
                inner: FakeProcessRunner::new(),
            });
            assert_eq!(shared.max_timeout(), Some(ceiling));
            let unbounded = SharedProcessRunner::new(FakeProcessRunner::new());
            assert_eq!(unbounded.max_timeout(), None);
        }
    }

    mod run {
        use super::*;

        #[test]
        fn delegates_run_through_shared_mutex() {
            let checked = sample_spec("shared-run", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("run-out");
                let mut shared = SharedProcessRunner::new(fake);
                assert_eq!(shared.run(&spec).as_ref().map(|o| o.stdout.as_str()), Ok("run-out"));
                assert_eq!(shared.inspect(|r| r.recorded().len()), Ok(1));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_with_timeout {
        use super::*;

        #[test]
        fn delegates_run_with_timeout_through_shared_mutex() {
            let checked = sample_spec("shared-timeout", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("timeout-out");
                let mut shared = SharedProcessRunner::new(CappedFakeRunner {
                    ceiling: Some(CliTimeoutSecs::const_new::<4>()),
                    inner: fake,
                });
                assert_eq!(
                    shared
                        .run_with_timeout(&spec, CliTimeoutSecs::const_new::<5>())
                        .as_ref()
                        .map(|o| o.stdout.as_str()),
                    Ok("timeout-out")
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_with_budget {
        use super::*;

        #[test]
        fn delegates_run_with_budget_and_rejects_zero_budget() {
            let checked = sample_spec("shared-budget", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("budget-out");
                let mut shared = SharedProcessRunner::new(fake);
                let limit = CliTimeoutSecs::const_new::<5>();
                assert_eq!(
                    shared.run_with_budget(&spec, limit, 0),
                    Err(ProcessError::TimedOut { timeout: limit })
                );
                assert_eq!(
                    shared.run_with_budget(&spec, limit, 500).as_ref().map(|o| o.stdout.as_str()),
                    Ok("budget-out")
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_cancellable {
        use super::*;

        #[test]
        fn delegates_run_cancellable_and_honors_cancelled_flag() {
            let checked = sample_spec("shared-cancel", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("cancel-out");
                let mut shared = SharedProcessRunner::new(fake);
                assert_eq!(shared.run_cancellable(&spec, &AtomicBool::new(true)), Ok(None));
                assert_eq!(
                    shared
                        .run_cancellable(&spec, &AtomicBool::new(false))
                        .as_ref()
                        .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Ok(Some("cancel-out"))
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn legacy_run_cancellable_adopts_unconfirmed_stop_handle_in_reaper() {
            use std::sync::atomic::Ordering;
            use std::sync::mpsc;

            struct OrphanedProcHandle {
                allow_stop: Arc<AtomicBool>,
                stopped_tx: Option<mpsc::SyncSender<()>>,
            }

            impl SpawnedProcess for OrphanedProcHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    if self.allow_stop.load(Ordering::Acquire) {
                        if let Some(tx) = self.stopped_tx.take() {
                            let _ = tx.send(());
                        }
                        Ok(())
                    } else {
                        Err(ProcessError::IoFailed("EPERM".to_owned()))
                    }
                }
            }

            struct UnconfirmedRunner {
                allow_stop: Arc<AtomicBool>,
                stopped_tx: Option<mpsc::SyncSender<()>>,
            }

            impl ProcessRunner for UnconfirmedRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::UnconfirmedTermination("stuck".to_owned()))
                }

                fn run_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&AtomicBool>,
                ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
                    Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("stuck".to_owned()),
                        crate::runner::BoxedSpawnedProcess::new(Box::new(OrphanedProcHandle {
                            allow_stop: Arc::clone(&self.allow_stop),
                            stopped_tx: self.stopped_tx.take(),
                        })),
                    ))
                }
            }

            let checked = sample_spec("shared-orphan", &[], "").map(|spec| {
                let allow_stop = Arc::new(AtomicBool::new(false));
                let (stopped_tx, stopped_rx) = mpsc::sync_channel::<()>(1);
                let mut shared = SharedProcessRunner::new(UnconfirmedRunner {
                    allow_stop: Arc::clone(&allow_stop),
                    stopped_tx: Some(stopped_tx),
                });
                assert_eq!(
                    shared.run_cancellable(&spec, &AtomicBool::new(false)),
                    Err(ProcessError::UnconfirmedTermination("stuck".to_owned()))
                );
                allow_stop.store(true, Ordering::Release);
                assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_cancellable_with_timeout {
        use super::*;

        #[test]
        fn delegates_run_cancellable_with_timeout_through_shared_mutex() {
            let checked = sample_spec("shared-cancel-timeout", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("cancel-timeout-out");
                let mut shared = SharedProcessRunner::new(fake);
                let limit = CliTimeoutSecs::const_new::<5>();
                assert_eq!(
                    shared
                        .run_cancellable_with_timeout(&spec, limit, &AtomicBool::new(false),)
                        .as_ref()
                        .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Ok(Some("cancel-timeout-out"))
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_cancellable_with_budget {
        use super::*;

        #[test]
        fn delegates_run_cancellable_with_budget_through_shared_mutex() {
            let checked = sample_spec("shared-cancel-budget", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("cancel-budget-out");
                let mut shared = SharedProcessRunner::new(fake);
                let limit = CliTimeoutSecs::const_new::<5>();
                assert_eq!(
                    shared
                        .run_cancellable_with_budget(&spec, limit, 500, &AtomicBool::new(false),)
                        .as_ref()
                        .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Ok(Some("cancel-budget-out"))
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_with_stop_handle {
        use super::*;

        #[test]
        fn delegates_run_with_stop_handle_and_enforces_zero_budget() {
            let checked = sample_spec("shared-stop", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("stop-out");
                let mut shared = SharedProcessRunner::new(fake);
                let limit = CliTimeoutSecs::const_new::<5>();
                let flag = AtomicBool::new(false);
                assert!(matches!(
                    shared.run_with_stop_handle(&spec, Some(limit), Some(0), Some(&flag)),
                    Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                ));
                let ok = shared.run_with_stop_handle(&spec, Some(limit), Some(500), Some(&flag));
                assert_eq!(
                    ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                    Some("stop-out")
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_with_env_policy {
        use super::*;

        #[test]
        fn forwards_scoped_env_policy_through_shared_and_threaded_spawner() {
            let checked = sample_spec("shared-env", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("direct-env");
                fake.push_stdout("threaded-env");
                let mut shared = SharedProcessRunner::new(fake);
                let policy_direct = ChildEnvPolicy::network_proxy_and_ca();
                let policy_threaded = ChildEnvPolicy::codex_operational();

                let ok = shared.run_with_env_policy(&spec, &policy_direct, None, None, None);
                assert_eq!(
                    ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                    Some("direct-env")
                );

                let mut threaded = ThreadedProcessSpawner::new(shared.clone());
                let out = threaded
                    .spawn_with_env_policy(
                        &spec,
                        &policy_threaded,
                        Some(CliTimeoutSecs::const_new::<5>()),
                        Some(5_000),
                    )
                    .ok()
                    .and_then(|mut handle| {
                        poll_until_done(&mut handle, Duration::from_secs(5)).ok()
                    });
                assert_eq!(out.as_ref().map(|p| p.stdout.as_str()), Some("threaded-env"));

                let recorded = shared.inspect(|inner| inner.recorded_env_policies().to_vec()).ok();
                assert_eq!(recorded, Some(vec![policy_direct, policy_threaded]));

                let mut f1 = FakeProcessRunner::new();
                f1.push_stdout("instant");
                let mut s1 = SharedProcessRunner::new(f1);
                assert!(s1.run(&spec).is_ok());

                let mut f2 = FakeProcessRunner::new();
                f2.push_stdout("manual");
                let clk = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
                let mut s2 = SharedProcessRunner::with_clock(f2, clk);
                assert!(s2.run(&spec).is_ok());
            });
            assert_eq!(checked, Some(()));
        }
    }
}
