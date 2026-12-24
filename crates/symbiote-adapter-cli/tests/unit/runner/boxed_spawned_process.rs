use super::super::{BoxedSpawnedProcess, ProcessStopStatus};
use super::*;

struct StubHandle {
    wait_result: Result<Option<ProcessOutput>, ProcessError>,
    kill_result: Result<(), ProcessError>,
    stop_status: ProcessStopStatus,
    consume_resource: bool,
}

impl SpawnedProcess for StubHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.wait_result.clone()
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.kill_result.clone()
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.stop_status.clone()
    }

    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        if self.consume_resource { None } else { Some(resource) }
    }
}

mod new {
    use super::*;

    #[test]
    fn wraps_dynamic_spawned_process_and_formats_debug() {
        let boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
            wait_result: Ok(None),
            kill_result: Ok(()),
            stop_status: ProcessStopStatus::StillRunning,
            consume_resource: false,
        }));
        assert!(format!("{boxed:?}").contains("BoxedSpawnedProcess"));
    }
}

mod spawned_process {
    use super::*;

    mod try_wait {
        use super::*;

        #[test]
        fn delegates_try_wait_to_inner_handle() {
            let expected = ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
            let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(Some(expected.clone())),
                kill_result: Ok(()),
                stop_status: ProcessStopStatus::ConfirmedStopped(
                    super::super::super::super::ConfirmedTermination::from_reaped_group(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    ),
                ),
                consume_resource: false,
            }));
            assert_eq!(boxed.try_wait(), Ok(Some(expected)));
        }
    }

    mod kill {
        use super::*;

        #[test]
        fn delegates_kill_to_inner_handle() {
            let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(None),
                kill_result: Err(ProcessError::IoFailed("eperm".to_owned())),
                stop_status: ProcessStopStatus::Inconclusive,
                consume_resource: false,
            }));
            assert_eq!(boxed.kill(), Err(ProcessError::IoFailed("eperm".to_owned())));
        }
    }

    mod poll_stop_status {
        use super::*;

        #[test]
        fn delegates_poll_stop_status_to_inner_handle() {
            let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(None),
                kill_result: Ok(()),
                stop_status: ProcessStopStatus::Inconclusive,
                consume_resource: false,
            }));
            assert_eq!(boxed.poll_stop_status(), ProcessStopStatus::Inconclusive);
        }
    }

    mod poll_stop_status_after_kill_exhaustion {
        use super::*;

        struct DistinctExhaustionHandle;
        impl SpawnedProcess for DistinctExhaustionHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                ProcessStopStatus::Inconclusive
            }
            fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
                ProcessStopStatus::StillRunning
            }
        }

        #[test]
        fn delegates_post_exhaustion_poll_to_inner_handle() {
            let mut boxed = BoxedSpawnedProcess::new(Box::new(DistinctExhaustionHandle));
            assert_eq!(boxed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(
                boxed.poll_stop_status_after_kill_exhaustion(),
                ProcessStopStatus::StillRunning
            );
        }
    }

    mod retain_resource {
        use super::*;

        #[test]
        fn delegates_retain_resource_to_inner_handle() {
            let mut returning = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(None),
                kill_result: Ok(()),
                stop_status: ProcessStopStatus::StillRunning,
                consume_resource: false,
            }));
            assert!(returning.retain_resource(Box::new(42u32)).is_some());

            let mut consuming = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(None),
                kill_result: Ok(()),
                stop_status: ProcessStopStatus::StillRunning,
                consume_resource: true,
            }));
            assert!(consuming.retain_resource(Box::new(42u32)).is_none());
        }
    }

    mod adopt_orphan_on_drop {
        use super::*;

        struct NonAdoptingStub;
        impl SpawnedProcess for NonAdoptingStub {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn adopt_orphan_on_drop(&self) -> bool {
                false
            }
        }

        #[test]
        fn delegates_adopt_orphan_on_drop_to_inner_handle() {
            let adopting = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(None),
                kill_result: Ok(()),
                stop_status: ProcessStopStatus::StillRunning,
                consume_resource: false,
            }));
            assert!(adopting.adopt_orphan_on_drop());

            let non_adopting = BoxedSpawnedProcess::new(Box::new(NonAdoptingStub));
            assert!(!non_adopting.adopt_orphan_on_drop());
        }
    }
}
