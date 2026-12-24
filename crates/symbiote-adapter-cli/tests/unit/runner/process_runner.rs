use std::sync::atomic::AtomicBool;

use super::*;

#[derive(Default)]
struct BudgetOnlyDefaultSpyRunner {
    ceiling: Option<CliTimeoutSecs>,
    plain_calls: usize,
    last_timeout: Option<CliTimeoutSecs>,
    last_budget_ms: Option<u64>,
    last_cancellable: bool,
}

impl ProcessRunner for BudgetOnlyDefaultSpyRunner {
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.ceiling
    }

    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.plain_calls += 1;
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, "plain".to_owned(), String::new()))
    }

    fn run_with_budget(
        &mut self,
        _spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.last_timeout = Some(timeout);
        self.last_budget_ms = Some(budget_ms);
        self.last_cancellable = false;
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, "budget".to_owned(), String::new()))
    }

    fn run_cancellable_with_budget(
        &mut self,
        _spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        _cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.last_timeout = Some(timeout);
        self.last_budget_ms = Some(budget_ms);
        self.last_cancellable = true;
        Ok(Some(ProcessOutput::new(
            ProcessExit::SUCCESS,
            "cancellable-budget".to_owned(),
            String::new(),
        )))
    }
}

mod run_with_stop_handle {
    use super::*;

    #[test]
    fn forwards_budget_only_calls_and_rejects_zero_budget() {
        let checked = sample_spec("default-runner", &[], "").map(|spec| {
            let ceiling = CliTimeoutSecs::const_new::<2>();
            let mut spy =
                BudgetOnlyDefaultSpyRunner { ceiling: Some(ceiling), ..Default::default() };
            let cancel = AtomicBool::new(false);

            // Zero budget with timeout=None fails closed without calling run().
            assert!(matches!(
                spy.run_with_stop_handle(&spec, None, Some(0), None),
                Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut {
                    timeout
                })) if timeout == ceiling
            ));
            assert_eq!(spy.plain_calls, 0);

            // Positive budget with timeout=None forwards to run_with_budget.
            let ok = spy.run_with_stop_handle(&spec, None, Some(250), None);
            assert_eq!(
                ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                Some("budget")
            );
            assert_eq!(spy.plain_calls, 0);
            assert_eq!(spy.last_budget_ms, Some(250));
            assert_eq!(spy.last_timeout, Some(CliTimeoutSecs::const_new::<1>()));

            // Cancellable budget-only call forwards to run_cancellable_with_budget clamped by ceiling.
            let ok_c = spy.run_with_stop_handle(&spec, None, Some(5_000), Some(&cancel));
            assert_eq!(
                ok_c.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                Some("cancellable-budget")
            );
            assert_eq!(spy.last_budget_ms, Some(5_000));
            assert_eq!(spy.last_timeout, Some(ceiling));
            assert!(spy.last_cancellable);

            // Cancelled flag short-circuits even when budget_ms is Some(0).
            assert!(matches!(
                spy.run_with_stop_handle(&spec, None, Some(0), Some(&AtomicBool::new(true))),
                Ok(None)
            ));

            // Exercise all 8 arms + cancelled + budget_ms=0 on FakeProcessRunner.
            let mut fake = FakeProcessRunner::new();
            for _ in 0..8 {
                fake.push_stdout("ok");
            }
            let cancelled = AtomicBool::new(true);
            let active = AtomicBool::new(false);
            let t = CliTimeoutSecs::const_new::<5>();
            assert!(matches!(
                fake.run_with_stop_handle(&spec, None, None, Some(&cancelled)),
                Ok(None)
            ));
            assert!(matches!(
                fake.run_with_stop_handle(&spec, Some(t), Some(0), None),
                Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
            ));
            for (c, lim, bud) in [
                (Some(&active), Some(t), Some(500)),
                (Some(&active), None, Some(500)),
                (Some(&active), Some(t), None),
                (Some(&active), None, None),
                (None, Some(t), Some(500)),
                (None, None, Some(500)),
                (None, Some(t), None),
                (None, None, None),
            ] {
                assert!(matches!(fake.run_with_stop_handle(&spec, lim, bud, c), Ok(Some(_))));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_with_env_policy {
    use super::*;

    #[test]
    fn default_impl_delegates_to_run_with_stop_handle() {
        let checked = sample_spec("default-env-runner", &[], "").map(|spec| {
            let mut spy = BudgetOnlyDefaultSpyRunner::default();
            let policy = ChildEnvPolicy::network_proxy_and_ca();
            let ok = spy.run_with_env_policy(&spec, &policy, None, Some(250), None);
            assert_eq!(
                ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                Some("budget")
            );
            assert_eq!(spy.last_budget_ms, Some(250));
        });
        assert_eq!(checked, Some(()));
    }
}
