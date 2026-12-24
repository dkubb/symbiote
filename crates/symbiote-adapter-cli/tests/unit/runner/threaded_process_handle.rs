use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use crate::{ProcessFailure, ThreadedProcessHandle};

use super::*;

fn spawn_fast_threaded_handle() -> Option<ThreadedProcessHandle> {
    let mut fake = FakeProcessRunner::new();
    fake.push_stdout("threaded-ok");
    let mut spawner = ThreadedProcessSpawner::new(fake);
    let spec = sample_spec("cli", &[], "")?;
    spawner.spawn(&spec).ok()
}

#[derive(Clone)]
struct GatedHandlelessUnconfirmedRunner {
    error: ProcessError,
    entered_tx: Option<mpsc::SyncSender<()>>,
    release_rx: Option<Arc<Mutex<Option<mpsc::Receiver<()>>>>>,
}

impl ProcessRunner for GatedHandlelessUnconfirmedRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(self.error.clone())
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if let Some(tx) = self.entered_tx.take() {
            let _ = tx.send(());
        }
        if let Some(rx_holder) = self.release_rx.take()
            && let Ok(mut guard) = rx_holder.lock()
            && let Some(rx) = guard.take()
        {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
        Err(ProcessFailure::Unconfirmed { error: self.error.clone(), stop_handle: None })
    }
}

fn spawn_handleless_unconfirmed(
    error: ProcessError,
) -> Option<(ThreadedProcessHandle, mpsc::Receiver<()>, mpsc::SyncSender<()>)> {
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let runner = GatedHandlelessUnconfirmedRunner {
        error,
        entered_tx: Some(entered_tx),
        release_rx: Some(Arc::new(Mutex::new(Some(release_rx)))),
    };
    let mut spawner = ThreadedProcessSpawner::new(runner);
    let spec = sample_spec("cli", &[], "")?;
    let handle = spawner.spawn(&spec).ok()?;
    Some((handle, entered_rx, release_tx))
}

mod is_cancelled {
    use super::*;

    #[test]
    fn starts_false_and_turns_true_after_kill() {
        let handle = spawn_fast_threaded_handle();
        assert!(handle.is_some());
        if let Some(mut handle) = handle {
            assert!(!handle.is_cancelled());
            let deadline = Instant::now() + Duration::from_secs(5);
            while handle.kill().is_err() {
                assert!(Instant::now() < deadline, "timed out waiting for kill");
                thread::sleep(Duration::from_millis(1));
            }
            assert!(handle.is_cancelled());
        }
    }
}

mod spawned_process {
    use super::*;

    mod try_wait {
        use super::*;

        #[test]
        fn returns_output_once_and_errors_on_repoll() {
            let handle = spawn_fast_threaded_handle();
            assert!(handle.is_some());
            if let Some(mut handle) = handle {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("threaded-ok"));
                assert!(handle.try_wait().is_err());
            }
        }

        #[test]
        fn preserves_handleless_unconfirmed_non_unconfirmed_error_as_permanent() {
            #[derive(Clone)]
            struct SilentExitRunner;
            impl ProcessRunner for SilentExitRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::NoScriptedResponse)
                }
                fn run_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&AtomicBool>,
                ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                    Ok(None)
                }
            }

            let timeout = CliTimeoutSecs::const_new::<3>();
            let spawned = spawn_handleless_unconfirmed(ProcessError::TimedOut { timeout });
            assert!(spawned.is_some());
            if let Some((mut handle, entered_rx, release_tx)) = spawned {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert_eq!(handle.try_wait(), Ok(None));
                assert_eq!(release_tx.send(()), Ok(()));
                let first = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(first, Err(ProcessError::TimedOut { timeout }));
                assert!(matches!(handle.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
            }

            if let Some(spec) = sample_spec("cli", &[], "") {
                let mut silent_spawner = ThreadedProcessSpawner::new(SilentExitRunner);
                if let Ok(mut silent) = silent_spawner.spawn(&spec) {
                    let out = poll_until_done(&mut silent, Duration::from_secs(5));
                    assert_eq!(
                        out,
                        Err(ProcessError::IoFailed(
                            "worker thread exited without output".to_owned()
                        ))
                    );
                }
            }
        }
    }

    mod kill {
        use super::*;

        #[test]
        fn confirms_termination_once_worker_thread_exits() {
            let handle = spawn_fast_threaded_handle();
            assert!(handle.is_some());
            if let Some(mut handle) = handle {
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.kill().is_err() {
                    assert!(Instant::now() < deadline, "timed out waiting for kill");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(handle.kill(), Ok(()));
            }
        }

        #[test]
        fn cancellation_never_converts_handleless_unconfirmed_into_confirmed_stopped() {
            let timeout = CliTimeoutSecs::const_new::<2>();
            let spawned = spawn_handleless_unconfirmed(ProcessError::TimedOut { timeout });
            assert!(spawned.is_some());
            if let Some((mut handle, entered_rx, release_tx)) = spawned {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(handle.kill().is_err());
                assert!(handle.is_cancelled());
                assert_eq!(release_tx.send(()), Ok(()));
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                    assert!(Instant::now() < deadline, "timed out waiting for worker exit");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert!(matches!(handle.kill(), Err(ProcessError::UnconfirmedTermination(_))));
            }
        }
    }

    mod poll_stop_status {
        use super::*;

        #[test]
        fn reports_confirmed_once_handle_completes_or_stops() {
            let handle = spawn_fast_threaded_handle();
            assert!(handle.is_some());
            if let Some(mut handle) = handle {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert!(out.is_ok());
                assert!(handle.poll_stop_status().is_confirmed());
            }
        }

        #[test]
        fn reports_inconclusive_after_cancelled_handleless_unconfirmed_io_failure() {
            let spawned = spawn_handleless_unconfirmed(ProcessError::IoFailed(
                "pipe broken while child stayed alive".to_owned(),
            ));
            assert!(spawned.is_some());
            if let Some((mut handle, entered_rx, release_tx)) = spawned {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(handle.kill().is_err());
                assert_eq!(release_tx.send(()), Ok(()));
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                    assert!(Instant::now() < deadline, "timed out waiting for worker exit");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert!(matches!(handle.kill(), Err(ProcessError::UnconfirmedTermination(_))));
            }
        }
    }

    mod poll_stop_status_after_kill_exhaustion {
        use crate::BoxedSpawnedProcess;

        use super::*;

        #[test]
        fn delegates_post_exhaustion_poll_to_retained_stop_handle() {
            #[derive(Clone)]
            struct ExhaustionConfirmingHandle;
            impl SpawnedProcess for ExhaustionConfirmingHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
                fn poll_stop_status(&mut self) -> ProcessStopStatus {
                    ProcessStopStatus::Inconclusive
                }
                fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
                    ProcessStopStatus::ConfirmedStopped(
                        super::super::super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    )
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            #[derive(Clone)]
            struct UnconfirmedWithStopHandleRunner;
            impl ProcessRunner for UnconfirmedWithStopHandleRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
                }
                fn run_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&AtomicBool>,
                ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                    Err(ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                        BoxedSpawnedProcess::new(Box::new(ExhaustionConfirmingHandle)),
                    ))
                }
            }

            if let Some(spec) = sample_spec("cli", &[], "") {
                let mut spawner = ThreadedProcessSpawner::new(UnconfirmedWithStopHandleRunner);
                if let Ok(mut handle) = spawner.spawn(&spec) {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                        assert!(Instant::now() < deadline, "timed out waiting for worker");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    assert!(handle.poll_stop_status_after_kill_exhaustion().is_confirmed());
                }
            }
        }
    }

    mod retain_resource {
        use super::*;

        #[test]
        fn returns_resource_after_worker_completion() {
            let handle = spawn_fast_threaded_handle();
            assert!(handle.is_some());
            if let Some(mut handle) = handle {
                drop(poll_until_done(&mut handle, Duration::from_secs(5)));
                let deadline = Instant::now() + Duration::from_secs(5);
                while !handle.poll_stop_status().is_confirmed() {
                    assert!(Instant::now() < deadline, "timed out confirming stop");
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(handle.retain_resource(Box::new(7u8)).is_some());
            }
        }
    }

    mod adopt_orphan_on_drop {
        use super::*;

        #[test]
        fn returns_true_while_worker_handle_is_running() {
            let handle = spawn_fast_threaded_handle();
            assert!(handle.is_some());
            if let Some(mut handle) = handle {
                assert!(handle.adopt_orphan_on_drop());
                drop(poll_until_done(&mut handle, Duration::from_secs(5)));
            }
        }
    }
}
