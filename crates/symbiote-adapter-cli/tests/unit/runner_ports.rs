mod spawned_process {
    use symbiote_adapter_cli::{ProcessError, ProcessOutput, SpawnedProcess};

    struct DefaultHandle;

    impl SpawnedProcess for DefaultHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    mod is_awaiting_post_exit_confirmation {
        use super::*;

        #[test]
        fn default_returns_false_fail_closed() {
            let handle = DefaultHandle;
            assert!(!handle.is_awaiting_post_exit_confirmation());
        }
    }
}

mod boxed_spawned_process {
    use symbiote_adapter_cli::{BoxedSpawnedProcess, ProcessError, ProcessOutput, SpawnedProcess};

    mod spawned_process {
        use super::*;

        mod is_awaiting_post_exit_confirmation {
            use super::*;

            struct AwaitingStub(bool);

            impl SpawnedProcess for AwaitingStub {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }

                fn is_awaiting_post_exit_confirmation(&self) -> bool {
                    self.0
                }
            }

            #[test]
            fn delegates_is_awaiting_post_exit_confirmation_to_inner_handle() {
                let waiting = BoxedSpawnedProcess::new(Box::new(AwaitingStub(true)));
                assert!(waiting.is_awaiting_post_exit_confirmation());

                let running = BoxedSpawnedProcess::new(Box::new(AwaitingStub(false)));
                assert!(!running.is_awaiting_post_exit_confirmation());
            }
        }
    }
}
