mod spawned_process {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{ProcessError, ProcessOutput, SpawnedProcess};

    struct DefaultPropHandle(u8);

    impl SpawnedProcess for DefaultPropHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            let _ = self.0;
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    mod is_awaiting_post_exit_confirmation {
        use super::*;

        proptest! {
            #[test]
            fn default_always_returns_false(seed in any::<u8>()) {
                let handle = DefaultPropHandle(seed);
                prop_assert!(!handle.is_awaiting_post_exit_confirmation());
            }
        }
    }
}

mod boxed_spawned_process {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{BoxedSpawnedProcess, ProcessError, ProcessOutput, SpawnedProcess};

    mod spawned_process {
        use super::*;

        mod is_awaiting_post_exit_confirmation {
            use super::*;

            struct PropAwaitingHandle(bool);

            impl SpawnedProcess for PropAwaitingHandle {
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

            proptest! {
                #[test]
                fn forwards_is_awaiting_post_exit_confirmation(waiting in any::<bool>()) {
                    let boxed = BoxedSpawnedProcess::new(Box::new(PropAwaitingHandle(waiting)));
                    prop_assert_eq!(boxed.is_awaiting_post_exit_confirmation(), waiting);
                }
            }
        }
    }
}
