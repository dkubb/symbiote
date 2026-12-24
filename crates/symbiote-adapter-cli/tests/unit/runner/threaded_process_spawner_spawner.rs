use super::*;

mod max_timeout {
    use super::*;

    #[test]
    fn delegates_max_timeout_to_inner_runner() {
        let spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
        assert_eq!(spawner.max_timeout(), None);
    }
}

mod spawn {
    use super::*;

    #[test]
    fn spawns_worker_thread_and_returns_output() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("spawned");
        let mut spawner = ThreadedProcessSpawner::new(fake);
        let checked = sample_spec("cli", &[], "").map(|spec| {
            let launched = spawner.spawn(&spec);
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("spawned"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_timeout {
    use super::*;

    #[test]
    fn spawns_worker_with_explicit_timeout() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("timed");
        let mut spawner = ThreadedProcessSpawner::new(fake);
        let checked = sample_spec("cli", &[], "").map(|spec| {
            let launched = spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("timed"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_budget {
    use crate::SharedProcessRunner;

    use super::*;

    #[test]
    fn times_out_zero_budget_and_succeeds_on_positive_budget() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("budgeted");
        let mut spawner = ThreadedProcessSpawner::new(SharedProcessRunner::new(fake));
        let checked = sample_spec("cli", &[], "").map(|spec| {
            let zero = spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 0);
            assert!(zero.is_ok());
            if let Ok(mut handle) = zero {
                assert!(matches!(
                    poll_until_done(&mut handle, Duration::from_secs(5)),
                    Err(ProcessError::TimedOut { .. })
                ));
            }
            let launched =
                spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 5_000);
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("budgeted"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_stop_handle {
    use crate::SharedProcessRunner;

    use super::*;

    #[test]
    fn times_out_zero_budget_and_succeeds_otherwise() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("stop-handle");
        let mut spawner = ThreadedProcessSpawner::new(SharedProcessRunner::new(fake));
        let checked = sample_spec("cli", &[], "").map(|spec| {
            let zero = spawner.spawn_with_stop_handle(
                &spec,
                Some(CliTimeoutSecs::const_new::<5>()),
                Some(0),
            );
            assert!(zero.is_ok());
            if let Ok(mut handle) = zero {
                assert!(matches!(
                    poll_until_done(&mut handle, Duration::from_secs(5)),
                    Err(ProcessError::TimedOut { .. })
                ));
            }
            let launched = spawner.spawn_with_stop_handle(
                &spec,
                Some(CliTimeoutSecs::const_new::<5>()),
                Some(5_000),
            );
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("stop-handle"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_env_policy {
    use crate::SharedProcessRunner;

    use super::*;

    #[test]
    fn forwards_env_policy_to_inner_runner() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("env-ok");
        let shared = SharedProcessRunner::new(fake);
        let mut spawner = ThreadedProcessSpawner::new(shared.clone());
        let policy = ChildEnvPolicy::network_proxy_and_ca();
        let checked = sample_spec("cli", &[], "").map(|spec| {
            let launched = spawner.spawn_with_env_policy(
                &spec,
                &policy,
                Some(CliTimeoutSecs::const_new::<5>()),
                Some(5_000),
            );
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("env-ok"));
            }
        });
        assert_eq!(checked, Some(()));
        assert_eq!(shared.inspect(|r| r.recorded_env_policies().to_vec()), Ok(vec![policy]));
    }
}
