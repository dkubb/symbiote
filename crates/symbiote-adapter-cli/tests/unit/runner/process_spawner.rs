use super::*;

struct NoopDefaultSpawned;

impl SpawnedProcess for NoopDefaultSpawned {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

#[derive(Default)]
struct BudgetOnlyDefaultSpySpawner {
    ceiling: Option<CliTimeoutSecs>,
    plain_calls: usize,
    last_timeout: Option<CliTimeoutSecs>,
    last_budget_ms: Option<u64>,
}

impl ProcessSpawner for BudgetOnlyDefaultSpySpawner {
    type Handle = NoopDefaultSpawned;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.ceiling
    }

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.plain_calls += 1;
        Ok(NoopDefaultSpawned)
    }

    fn spawn_with_budget(
        &mut self,
        _spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.last_timeout = Some(timeout);
        self.last_budget_ms = Some(budget_ms);
        Ok(NoopDefaultSpawned)
    }
}

mod spawn_with_stop_handle {
    use super::*;

    #[test]
    fn forwards_budget_only_spawns_and_rejects_zero_budget() {
        let checked = sample_spec("default-spawner", &[], "").map(|spec| {
            let ceiling = CliTimeoutSecs::const_new::<2>();
            let mut spy =
                BudgetOnlyDefaultSpySpawner { ceiling: Some(ceiling), ..Default::default() };
            assert!(matches!(
                spy.spawn_with_stop_handle(&spec, None, Some(0)),
                Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut {
                    timeout
                })) if timeout == ceiling
            ));
            assert_eq!(spy.plain_calls, 0);

            assert!(spy.spawn_with_stop_handle(&spec, None, Some(250)).is_ok());
            assert_eq!(spy.plain_calls, 0);
            assert_eq!(spy.last_budget_ms, Some(250));
            assert_eq!(spy.last_timeout, Some(CliTimeoutSecs::const_new::<1>()));

            assert!(spy.spawn_with_stop_handle(&spec, None, Some(5_000)).is_ok());
            assert_eq!(spy.last_budget_ms, Some(5_000));
            assert_eq!(spy.last_timeout, Some(ceiling));

            let t = CliTimeoutSecs::const_new::<5>();
            for (lim, bud) in
                [(Some(t), Some(500)), (None, Some(500)), (Some(t), None), (None, None)]
            {
                assert!(spy.spawn_with_stop_handle(&spec, lim, bud).is_ok());
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_env_policy {
    use super::*;

    #[test]
    fn default_impl_delegates_to_spawn_with_stop_handle() {
        let checked = sample_spec("default-env-spawner", &[], "").map(|spec| {
            let mut spy = BudgetOnlyDefaultSpySpawner::default();
            let policy = ChildEnvPolicy::network_proxy_and_ca();
            assert!(spy.spawn_with_env_policy(&spec, &policy, None, Some(300)).is_ok());
            assert_eq!(spy.last_budget_ms, Some(300));
        });
        assert_eq!(checked, Some(()));
    }
}
