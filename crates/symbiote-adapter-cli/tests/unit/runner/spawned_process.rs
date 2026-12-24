use super::*;

struct DefaultStopHandle {
    try_wait_calls: usize,
}

impl SpawnedProcess for DefaultStopHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.try_wait_calls += 1;
        Ok(Some(
            ProcessOutput::new(ProcessExit::SUCCESS, "unused", "")
                .with_containment_tier(ContainmentTier::FullContainment),
        ))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

mod poll_stop_status {
    use super::*;

    #[test]
    fn default_fails_closed_without_calling_try_wait_or_minting_confirmed() {
        let mut handle = DefaultStopHandle { try_wait_calls: 0 };
        let status = handle.poll_stop_status();
        assert_eq!(status, ProcessStopStatus::Inconclusive);
        assert!(!status.is_confirmed());
        assert_eq!(status.termination(), None);
        assert_eq!(handle.try_wait_calls, 0);
    }
}

mod poll_stop_status_after_kill_exhaustion {
    use super::*;

    #[test]
    fn default_delegates_to_poll_stop_status() {
        struct CustomPollHandle;
        impl SpawnedProcess for CustomPollHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                ProcessStopStatus::StillRunning
            }
        }

        let mut default_handle = DefaultStopHandle { try_wait_calls: 0 };
        assert_eq!(
            default_handle.poll_stop_status_after_kill_exhaustion(),
            ProcessStopStatus::Inconclusive
        );
        assert_eq!(default_handle.try_wait_calls, 0);

        let mut custom_handle = CustomPollHandle;
        assert_eq!(
            custom_handle.poll_stop_status_after_kill_exhaustion(),
            ProcessStopStatus::StillRunning
        );
    }
}

mod retain_resource {
    use super::*;

    #[test]
    fn default_returns_resource_to_caller() {
        let mut handle = DefaultStopHandle { try_wait_calls: 0 };
        let returned = handle.retain_resource(Box::new(42u32));
        assert!(returned.is_some());
    }
}

mod adopt_orphan_on_drop {
    use super::*;

    struct SimChild;
    impl ManagedChildPort for SimChild {
        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Running)
        }
        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            Ok(None)
        }
        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            Err(std::io::Error::other("sim unkillable"))
        }
        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }
    struct SimCtrl;
    impl ProcessControlPort for SimCtrl {
        type Child = SimChild;
        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
        ) -> std::io::Result<Self::Child> {
            Ok(SimChild)
        }
        fn start_stdin(
            &mut self,
            _child: &mut Self::Child,
            _stdin: &CommandStdin,
        ) -> std::io::Result<Option<ChildStdinStream>> {
            Ok(None)
        }
        fn start_stdout(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(None)
        }
        fn start_stderr(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(None)
        }
    }

    #[test]
    fn default_returns_true_for_real_handles_and_false_for_non_adopting_std_handle() {
        let handle = DefaultStopHandle { try_wait_calls: 0 };
        assert!(handle.adopt_orphan_on_drop());
        if let Some(spec) = sample_spec("sim-no-orphan", &[], "") {
            let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::new(ManualClock::new()),
                SimCtrl,
                CliTimeoutSecs::const_new::<1>(),
            );
            if let Ok(spawned) = runner.spawn(&spec) {
                assert!(!spawned.adopt_orphan_on_drop());
            }
            // Synchronous run() hitting timeout + unconfirmed kill must return promptly without spawning an orphan thread.
            let err = runner.run_with_budget(&spec, CliTimeoutSecs::const_new::<1>(), 1);
            assert!(matches!(err, Err(ProcessError::UnconfirmedTermination(_))));
        }
    }
}
