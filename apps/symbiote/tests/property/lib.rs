use proptest::prelude::*;
#[cfg(feature = "sim")]
use serde_json::Value;
use symbiote_adapter_cli::FakeProcessRunner;

#[cfg(feature = "sim")]
use super::execute_command_with;
use super::parse_cli_args;

mod execute_command_with {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[cfg(feature = "sim")]
        #[test]
        fn demo_json_command_is_deterministic_for_any_seed(seed in any::<u64>()) {
            let seed_arg = seed.to_string();
            let parsed = parse_cli_args(["demo", "--seed", seed_arg.as_str(), "--json"]);
            prop_assert!(parsed.is_ok());
            if let Ok(cmd) = parsed {
                let first = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                let second = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                prop_assert_eq!(&first, &second);
                if let Ok(raw) = first {
                    let val = serde_json::from_str::<Value>(&raw);
                    prop_assert!(val.is_ok());
                    if let Ok(v) = val {
                        prop_assert_eq!(v["seed"].as_u64(), Some(seed));
                        prop_assert_eq!(v["splices_admitted"].as_u64(), Some(2));
                    }
                }
            }
        }

        #[test]
        fn run_command_forwards_provider_env_policy_through_dyn_process_runner(
            use_codex in any::<bool>(),
            budget_ms in 1u64..=10_000,
            cancelled_flag in any::<bool>(),
        ) {
            use std::sync::atomic::{AtomicBool, Ordering};
            use serde_json::json;
            use symbiote_adapter_cli::{
                ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
                ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner,
                ProgramName, SharedProcessRunner,
            };

            #[derive(Default)]
            struct PropEnvSpyRunner {
                env_policy: Option<ChildEnvPolicy>,
                timeout: Option<CliTimeoutSecs>,
                budget_ms: Option<u64>,
                cancelled: Option<bool>,
            }

            impl ProcessRunner for PropEnvSpyRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
                }

                fn run_with_env_policy(
                    &mut self,
                    _spec: &CommandSpec,
                    env_policy: &ChildEnvPolicy,
                    timeout: Option<CliTimeoutSecs>,
                    budget_ms: Option<u64>,
                    cancelled: Option<&AtomicBool>,
                ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                    self.env_policy = Some(env_policy.clone());
                    self.timeout = timeout;
                    self.budget_ms = budget_ms;
                    self.cancelled = cancelled.map(|flag| flag.load(Ordering::Acquire));
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "ok".to_owned(),
                        String::new(),
                    )))
                }
            }

            let expected_policy = if use_codex {
                ChildEnvPolicy::codex_operational()
            } else {
                ChildEnvPolicy::network_proxy_and_ca()
            };
            let mut spy = PropEnvSpyRunner::default();
            let spec = CommandSpec {
                program: ProgramName::AGY,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let limit = CliTimeoutSecs::const_new::<5>();
            let cancel = AtomicBool::new(cancelled_flag);
            let direct_res = super::super::DynProcessRunner(&mut spy).run_with_env_policy(
                &spec,
                &expected_policy,
                Some(limit),
                Some(budget_ms),
                Some(&cancel),
            );
            prop_assert!(direct_res.is_ok());
            prop_assert_eq!(spy.env_policy, Some(expected_policy.clone()));
            prop_assert_eq!(spy.timeout, Some(limit));
            prop_assert_eq!(spy.budget_ms, Some(budget_ms));
            prop_assert_eq!(spy.cancelled, Some(cancelled_flag));

            let mut fake = FakeProcessRunner::new();
            for note in ["p", "v"] {
                let payload = if use_codex {
                    json!({
                        "type": "item.completed",
                        "item": {
                            "type": "agent_message",
                            "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                        }
                    })
                } else {
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": [note] }
                    })
                };
                fake.push_stdout(payload.to_string());
            }
            let clock = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
            let shared = SharedProcessRunner::with_clock(fake, std::sync::Arc::clone(&clock));
            let provider = if use_codex { "codex" } else { "agy" };
            let parsed = parse_cli_args(["run", "--provider", provider, "--goal", "g"]);
            prop_assert!(parsed.is_ok());
            if let Ok(cmd) = parsed {
                let temp_id = symbiote_runtime::OsTempIdPort::new();
                let drain_wait = symbiote_runtime::ClockDrainWait::new(clock.as_ref());
                let res = super::super::execute_command_with_ports(
                    &cmd,
                    shared.clone(),
                    |_| None,
                    clock.as_ref(),
                    &temp_id,
                    &drain_wait,
                );
                prop_assert!(res.is_ok());
                let recorded = shared
                    .inspect(|r| r.recorded_env_policies().to_vec())
                    .unwrap_or_default();
                prop_assert_eq!(recorded, vec![expected_policy; 2]);
            }
        }

        #[test]
        fn sync_runner_spawner_forwards_env_policy_and_maps_all_runner_outcomes(
            use_codex in any::<bool>(),
            budget_ms in 1u64..=10_000,
        ) {
            use std::sync::atomic::AtomicBool;
            use symbiote_adapter_cli::{
                ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
                ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner,
                ProcessSpawner, ProgramName, SpawnedProcess,
            };

            struct PropSyncSpy {
                mode: u8,
                env_policy: Option<ChildEnvPolicy>,
                timeout: Option<CliTimeoutSecs>,
                budget_ms: Option<u64>,
            }

            impl ProcessRunner for PropSyncSpy {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
                }

                fn run_with_env_policy(
                    &mut self,
                    _spec: &CommandSpec,
                    env_policy: &ChildEnvPolicy,
                    timeout: Option<CliTimeoutSecs>,
                    budget_ms: Option<u64>,
                    _cancelled: Option<&AtomicBool>,
                ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                    self.env_policy = Some(env_policy.clone());
                    self.timeout = timeout;
                    self.budget_ms = budget_ms;
                    match self.mode {
                        0 => Ok(Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "env-ok".to_owned(),
                            String::new(),
                        ))),
                        1 => Ok(None),
                        _ => Err(ProcessFailure::from_error(ProcessError::TimedOut {
                            timeout: timeout.unwrap_or(CliTimeoutSecs::DEFAULT),
                        })),
                    }
                }
            }

            let policy = if use_codex {
                ChildEnvPolicy::codex_operational()
            } else {
                ChildEnvPolicy::network_proxy_and_ca()
            };
            let limit = CliTimeoutSecs::const_new::<6>();
            let spec = CommandSpec {
                program: ProgramName::AGY,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            for outcome_mode in 0u8..=2u8 {
                let mut spy = PropSyncSpy {
                    mode: outcome_mode,
                    env_policy: None,
                    timeout: None,
                    budget_ms: None,
                };
                let res = super::super::SyncRunnerSpawner(&mut spy).spawn_with_env_policy(
                    &spec,
                    &policy,
                    Some(limit),
                    Some(budget_ms),
                );
                prop_assert_eq!(spy.env_policy, Some(policy.clone()));
                prop_assert_eq!(spy.timeout, Some(limit));
                prop_assert_eq!(spy.budget_ms, Some(budget_ms));
                match outcome_mode {
                    0 => {
                        prop_assert!(res.is_ok());
                        if let Ok(mut handle) = res {
                            let waited = handle.try_wait();
                            prop_assert_eq!(
                                waited.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                Ok(Some("env-ok"))
                            );
                        }
                    }
                    1 => {
                        let is_missing_output = matches!(
                            res,
                            Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
                        );
                        prop_assert!(is_missing_output);
                    }
                    _ => {
                        let is_timeout = matches!(
                            res,
                            Err(ProcessFailure::Terminal(ProcessError::TimedOut { timeout }))
                                if timeout == limit
                        );
                        prop_assert!(is_timeout);
                    }
                }
            }
        }
    }
}

mod plan_process_runner {
    use proptest::prelude::*;
    use symbiote::{ExecutionMode, plan_process_runner};
    use symbiote_adapter_cli::{CliTimeoutSecs, ProcessSpawner};
    use symbiote_runtime::SystemClock;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1))]

        #[test]
        fn permits_the_full_task_timeout_in_either_mode(_case in Just(())) {
            for mode in [ExecutionMode::Execute, ExecutionMode::DryRun] {
                let runner = plan_process_runner(mode, SystemClock::new());
                prop_assert_eq!(runner.max_timeout(), Some(CliTimeoutSecs::MAX));
            }
        }
    }
}

mod run_cli {
    use proptest::prelude::*;
    use serde_json::Value;
    use symbiote::{
        AppError, BudgetStopResumability, MaxTicks, execute_command_with_ports, parse_cli_args,
        run_cli,
    };
    use symbiote_adapter_cli::FakeProcessRunner;
    use symbiote_runtime::{ClockDrainWait, ManualClock, OsTempIdPort};

    const PLAN: &str = "tests/fixtures/parallel_tasks.yaml";

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn honors_capacity_but_stops_before_the_first_task_at_one_tick(capacity in 1u16..=64) {
            let cap = capacity.to_string();
            let args = ["run-plan", PLAN, "--capacity", &cap];
            let dry = run_cli(args.into_iter().chain(["--dry-run", "--json"]))?;
            let summary: Value = serde_json::from_str(&dry)?;
            prop_assert_eq!(summary["capacity"].as_u64(), Some(u64::from(capacity)));
            prop_assert_eq!(summary["task_count"].as_u64(), Some(2));

            let cmd = parse_cli_args(args.into_iter().chain(["--max-ticks", "1"]))?;
            let clock = ManualClock::new();
            let temp_id = OsTempIdPort::new();
            let drain_wait = ClockDrainWait::new(&clock);
            let result = execute_command_with_ports(
                &cmd,
                FakeProcessRunner::new(),
                |_| None,
                &clock,
                &temp_id,
                &drain_wait,
            );
            prop_assert_eq!(result, Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<1>(),
                resumability: BudgetStopResumability::Transient,
            }));
        }

        #[test]
        fn rejects_a_base_url_too_long_for_the_responses_suffix(len in 2039usize..=2048) {
            let prefix = "https://example.org/";
            let url = format!("{prefix}{}", "a".repeat(len - prefix.len()));
            let cmd = parse_cli_args([
                "run", "--provider", "openresponses", "--goal", "probe", "--model", "m",
                "--base-url", &url,
            ])?;
            let clock = ManualClock::new();
            let temp_id = OsTempIdPort::new();
            let drain_wait = ClockDrainWait::new(&clock);
            let result = execute_command_with_ports(
                &cmd,
                FakeProcessRunner::new(),
                |_| None,
                &clock,
                &temp_id,
                &drain_wait,
            );
            prop_assert!(matches!(result, Err(AppError::InvalidConfig { field: "base_url", .. })),
                "unexpected result: {result:?}");
        }

        #[test]
        fn shows_help_without_loading_the_plan(name in "[a-z]{1,16}") {
            let help = run_cli(["run-plan", &name, "--help"])?;
            prop_assert!(help.contains("--max-ticks"));
        }
    }
}

mod execute_plan_with_spawner {
    use proptest::prelude::*;
    use symbiote_adapter_cli::FakeProcessRunner;

    use super::super::{
        CatalogMode, CliExecutionMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks,
        OutputFormat, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions,
        SyncRunnerSpawner, execute_plan_with_spawner,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn rejects_nonexistent_plan_path_fail_closed(suffix in "[a-z0-9]{4,12}") {
            let path = format!("/nonexistent-symbiote-plan-{suffix}/plan.yaml");
            if let Ok(plan_path) = PlanPath::try_new(path) {
                let opts = RunPlanOptions {
                    plan_path,
                    provider: CliProviderChoice::Agy,
                    worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                    model: None,
                    capacity: crate::PlanCapacity::Explicit(
                        symbiote_scheduler::Capacity::const_new::<1>(),
                    ),
                    filter: PlanFilterMode::Runnable,
                    catalog: CatalogMode::None,
                    state_dir: None,
                    resume: ResumeMode::Fresh,
                    execution_mode: ExecutionMode::DryRun,
                    max_ticks: MaxTicks::const_new::<16>(),
                    poll_ms: PollIntervalMs::const_new::<1>(),
                    max_blocked_polls: MaxBlockedPolls::const_new::<16>(),
                    task_timeout: None,
                    liveness_timeout_secs: None,
                    build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                    gate_config: None,
                    format: OutputFormat::Json,
                };
                let mut runner = FakeProcessRunner::new();
                let out = execute_plan_with_spawner(
                    &opts,
                    SyncRunnerSpawner(&mut runner),
                    |_| {},
                    |_| {},
                );
                prop_assert!(out.is_err());
            }
        }
    }
}

mod full_dispatch_and_adapters {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::ffi::OsString;
    use std::fs;
    use std::sync::Arc;

    use proptest::prelude::*;
    use serde_json::{Value, json};
    use symbiote_adapter_cli::{
        ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
        ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, ProgramName,
        SpawnedProcess,
    };
    use symbiote_runtime::{ClockDrainWait, ManualClock, OsTempIdPort};

    use super::super::{
        AppError, CliCommand, DynProcessRunner, OutputFormat, ReadyProcessHandle,
        SyncRunnerSpawner, execute_command_with, execute_command_with_clock_and_temp_id,
        execute_command_with_ports, parse_cli_args, run_cli, run_cli_os_with_progress,
        run_cli_os_with_progress_and_interrupt, run_cli_with_progress, system_env_var,
    };

    struct UnifiedPropRunner {
        max_timeout_val: Option<CliTimeoutSecs>,
        stop_mode: u8,
        outputs: std::collections::VecDeque<Result<ProcessOutput, ProcessError>>,
    }

    impl UnifiedPropRunner {
        fn new(max_timeout_val: Option<CliTimeoutSecs>, stop_mode: u8) -> Self {
            Self { max_timeout_val, stop_mode, outputs: std::collections::VecDeque::new() }
        }

        fn push_stdout(&mut self, stdout: String) {
            self.outputs.push_back(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                stdout,
                String::new(),
            )));
        }

        fn next_output(&mut self) -> Result<ProcessOutput, ProcessError> {
            self.outputs.pop_front().unwrap_or_else(|| {
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
            })
        }
    }

    impl ProcessRunner for UnifiedPropRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.max_timeout_val
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.next_output()
        }

        fn run_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
        ) -> Result<ProcessOutput, ProcessError> {
            self.next_output()
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            _budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.next_output()
        }

        fn run_cancellable(
            &mut self,
            _spec: &CommandSpec,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            if cancelled.load(Ordering::Acquire) { Ok(None) } else { self.next_output().map(Some) }
        }

        fn run_cancellable_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            if cancelled.load(Ordering::Acquire) { Ok(None) } else { self.next_output().map(Some) }
        }

        fn run_cancellable_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            _budget_ms: u64,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            if cancelled.load(Ordering::Acquire) { Ok(None) } else { self.next_output().map(Some) }
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if cancelled.is_some_and(|c| c.load(Ordering::Acquire)) || self.stop_mode == 1 {
                return Ok(None);
            }
            if self.stop_mode == 2 {
                return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                    timeout: timeout.unwrap_or(CliTimeoutSecs::DEFAULT),
                }));
            }
            self.next_output().map(Some).map_err(ProcessFailure::from_error)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
        }
    }

    fn test_env_with_openresponses(key: &str) -> Option<String> {
        match key {
            "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
            "OPENRESPONSES_MODEL" => Some("gpt-5".to_owned()),
            _ => None,
        }
    }

    fn test_env_empty(_key: &str) -> Option<String> {
        None
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn dyn_runner_ready_handle_and_sync_spawner_forward_all_methods(
            timeout_secs in 1u16..=60,
            budget_ms in 1u64..=5_000,
            cancelled_flag in any::<bool>(),
        ) {
            let timeout = CliTimeoutSecs::try_new(
                core::num::NonZeroU16::new(timeout_secs).unwrap_or(core::num::NonZeroU16::MIN),
            )
            .unwrap_or(CliTimeoutSecs::DEFAULT);
            let spec = CommandSpec {
                program: ProgramName::AGY,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let cancel = AtomicBool::new(cancelled_flag);
            let mut inner = UnifiedPropRunner::new(Some(timeout), 0);
            let mut dyn_r = DynProcessRunner(&mut inner);
            prop_assert_eq!(dyn_r.max_timeout(), Some(timeout));
            prop_assert!(dyn_r.run(&spec).is_ok());
            prop_assert!(dyn_r.run_with_timeout(&spec, timeout).is_ok());
            prop_assert!(dyn_r.run_with_budget(&spec, timeout, budget_ms).is_ok());
            prop_assert_eq!(
                dyn_r.run_cancellable(&spec, &cancel).ok().flatten().is_some(),
                !cancelled_flag
            );
            prop_assert_eq!(
                dyn_r.run_cancellable_with_timeout(&spec, timeout, &cancel).ok().flatten().is_some(),
                !cancelled_flag
            );
            prop_assert_eq!(
                dyn_r.run_cancellable_with_budget(&spec, timeout, budget_ms, &cancel).ok().flatten().is_some(),
                !cancelled_flag
            );
            prop_assert_eq!(
                dyn_r.run_with_stop_handle(&spec, Some(timeout), Some(budget_ms), Some(&cancel)).ok().flatten().is_some(),
                !cancelled_flag
            );

            // ReadyProcessHandle try_wait (1st Some, 2nd Err) and kill
            let mut handle = ReadyProcessHandle(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "ready".to_owned(),
                String::new(),
            )));
            prop_assert!(handle.try_wait().ok().flatten().is_some());
            prop_assert!(handle.try_wait().is_err());
            let mut killed = ReadyProcessHandle(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "to-kill".to_owned(),
                String::new(),
            )));
            prop_assert!(killed.kill().is_ok());
            prop_assert!(killed.try_wait().is_err());

            // SyncRunnerSpawner max_timeout, spawn, spawn_with_timeout, spawn_with_budget, spawn_with_stop_handle
            let mut sp_inner = UnifiedPropRunner::new(Some(timeout), 0);
            let mut sp = SyncRunnerSpawner(&mut sp_inner);
            prop_assert_eq!(sp.max_timeout(), Some(timeout));
            prop_assert!(sp.spawn(&spec).is_ok());
            prop_assert!(sp.spawn_with_timeout(&spec, timeout).is_ok());
            prop_assert!(sp.spawn_with_budget(&spec, timeout, budget_ms).is_ok());
            prop_assert!(sp.spawn_with_stop_handle(&spec, Some(timeout), Some(budget_ms)).is_ok());

            let mut none_inner = UnifiedPropRunner::new(None, 1);
            prop_assert!(SyncRunnerSpawner(&mut none_inner).spawn_with_stop_handle(&spec, None, None).is_err());
            let mut err_inner = UnifiedPropRunner::new(None, 2);
            prop_assert!(SyncRunnerSpawner(&mut err_inner).spawn_with_stop_handle(&spec, Some(timeout), None).is_err());
        }

        #[test]
        fn execute_command_with_ports_dispatches_every_cli_command_variant(
            seed in 1u64..=8,
            chaos in any::<bool>(),
            slug in "[a-z0-9]{2,8}",
        ) {
            let clock = Arc::new(ManualClock::new());
            let temp_id = OsTempIdPort::new();
            let drain_wait = ClockDrainWait::new(Arc::clone(&clock));

            // Help and Version
            for args in [vec!["--help".to_owned()], vec!["--version".to_owned()], vec!["schema".to_owned()]] {
                if let Ok(cmd) = parse_cli_args(&args) {
                    let out = execute_command_with_ports(
                        &cmd,
                        UnifiedPropRunner::new(None, 0),
                        test_env_empty,
                        &clock,
                        &temp_id,
                        &drain_wait,
                    );
                    prop_assert!(out.is_ok());
                    if let Ok(text) = out {
                        prop_assert!(!text.ends_with('\n'));
                    }
                }
            }

            // Demo (both clean and chaos) & Dst
            #[cfg(feature = "sim")]
            {
                let mut demo_args = vec!["demo".to_owned(), "--seed".to_owned(), seed.to_string()];
                if chaos {
                    demo_args.push("--chaos".to_owned());
                }
                if let Ok(cmd) = parse_cli_args(&demo_args) {
                    let out = execute_command_with_clock_and_temp_id(
                        &cmd,
                        UnifiedPropRunner::new(None, 0),
                        test_env_empty,
                        &clock,
                        &temp_id,
                    );
                    prop_assert!(out.is_ok());
                }
                if let Ok(cmd) = parse_cli_args(["dst", "--start-seed", &seed.to_string(), "--seeds", "1", "--json"]) {
                    let out = execute_command_with(
                        &cmd,
                        UnifiedPropRunner::new(None, 0),
                        test_env_empty,
                    );
                    prop_assert!(out.is_ok());
                }
            }

            // Run (OpenResponses Err + Ok)
            if let Ok(cmd) = parse_cli_args(["run", "--provider", "openresponses", "--goal", "ship", "--json"]) {
                let missing = execute_command_with_ports(
                    &cmd,
                    UnifiedPropRunner::new(None, 0),
                    test_env_empty,
                    &clock,
                    &temp_id,
                    &drain_wait,
                );
                prop_assert!(missing.is_err());

                let mut or_runner = UnifiedPropRunner::new(None, 0);
                for note in ["p", "v"] {
                    let body = json!({
                        "id": format!("resp-{note}"),
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{
                                "type": "output_text",
                                "text": json!({"outcome": 1, "context_delta": [note]}).to_string()
                            }]
                        }]
                    });
                    or_runner.push_stdout(format!("{body}\n200"));
                }
                let ok_res = execute_command_with_ports(
                    &cmd,
                    or_runner,
                    test_env_with_openresponses,
                    &clock,
                    &temp_id,
                    &drain_wait,
                );
                prop_assert!(ok_res.is_ok());
            }

            // Status & Reconcile (error on nonexistent dir)
            let missing_dir = format!("/nonexistent-symbiote-lib-prop-{slug}");
            if let Ok(status_cmd) = parse_cli_args(["status", &missing_dir]) {
                prop_assert!(execute_command_with_ports(
                    &status_cmd,
                    UnifiedPropRunner::new(None, 0),
                    test_env_empty,
                    &clock,
                    &temp_id,
                    &drain_wait,
                ).is_err());
            }
            if let Ok(rec_cmd) = parse_cli_args(["reconcile", "--state-dir", &missing_dir, "--all", "--evidence", "checked"]) {
                prop_assert!(execute_command_with_ports(
                    &rec_cmd,
                    UnifiedPropRunner::new(None, 0),
                    test_env_empty,
                    &clock,
                    &temp_id,
                    &drain_wait,
                ).is_err());
            }

            // RunPlan (DryRun & Execute via SyncRunnerSpawner, plus Status on resulting state_dir)
            let tmp = std::env::temp_dir().join(format!("symbiote-lib-prop-{}-{slug}", std::process::id()));
            drop(fs::remove_dir_all(&tmp));
            let work = tmp.join("work");
            let state = tmp.join("state");
            let plan = tmp.join("plan.yaml");
            prop_assert!(fs::create_dir_all(&work).is_ok());
            let yaml = format!(
                "tasks:\n  - id: T-LIB-1\n    title: Lib prop task\n    status: pending\n    git_worktree_path: {}\n",
                work.display()
            );
            prop_assert!(fs::write(&plan, &yaml).is_ok());

            if let Ok(dry_cmd) = parse_cli_args(["run-plan", &plan.to_string_lossy(), "--dry-run", "--json"]) {
                let dry_out = execute_command_with_ports(
                    &dry_cmd,
                    UnifiedPropRunner::new(None, 0),
                    test_env_empty,
                    &clock,
                    &temp_id,
                    &drain_wait,
                );
                prop_assert!(dry_out.is_ok());
            }

            if let Ok(bad_plan_cmd) = parse_cli_args(["run-plan", &missing_dir, "--dry-run"]) {
                let bad_plan_out = execute_command_with_ports(
                    &bad_plan_cmd,
                    UnifiedPropRunner::new(None, 0),
                    test_env_empty,
                    &clock,
                    &temp_id,
                    &drain_wait,
                );
                prop_assert!(bad_plan_out.is_err());
            }

            if let Ok(exec_cmd) = parse_cli_args([
                "run-plan",
                &plan.to_string_lossy(),
                "--provider",
                "agy",
                "--state-dir",
                &state.to_string_lossy(),
                "--json",
            ]) {
                let mut runner = UnifiedPropRunner::new(None, 0);
                runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": ["done"] }
                    })
                    .to_string(),
                );
                let exec_out = execute_command_with_ports(
                    &exec_cmd,
                    runner,
                    test_env_empty,
                    &clock,
                    &temp_id,
                    &drain_wait,
                );
                prop_assert!(exec_out.is_ok());

                if let Ok(status_ok_cmd) = parse_cli_args(["status", &state.to_string_lossy(), "--json"]) {
                    let status_res = execute_command_with_ports(
                        &status_ok_cmd,
                        UnifiedPropRunner::new(None, 0),
                        test_env_empty,
                        &clock,
                        &temp_id,
                        &drain_wait,
                    );
                    prop_assert!(status_res.is_ok());
                }
            }

            // Reconcile Ok path via run_cli / execute_command_with_ports on seeded in-doubt session
            let rec_dir = tmp.join("reconcile-state");
            prop_assert!(fs::create_dir_all(&rec_dir).is_ok());
            let bindings_json = r#"{"filter":"runnable","capacity":1,"bindings":[]}"#;
            prop_assert!(fs::write(rec_dir.join("plan_bindings.json"), bindings_json).is_ok());
            if let Ok(rec_persist) = symbiote_runtime::SessionPersistence::open(&rec_dir)
                && let Ok((rec_store, rec_ctx_log, rec_ctxs)) =
                    rec_persist.open_session_logs::<String>()
            {
                struct SilentSeedWorker;

                impl symbiote_runtime::WorkerPort<String> for SilentSeedWorker {
                    fn producer_provenance(
                        &self,
                        _job: &symbiote_runtime::DispatchedJob<String>,
                    ) -> symbiote_runtime::ProducerProvenance {
                        symbiote_runtime::ProducerProvenance::Synthetic
                    }

                    fn dispatch(
                        &mut self,
                        _job: symbiote_runtime::DispatchedJob<String>,
                    ) -> Result<(), symbiote_runtime::WorkerError> {
                        Ok(())
                    }

                    fn send_cancel(
                        &mut self,
                        _job: symbiote_kernel::JobId,
                        _signal: symbiote_runtime::CancelSignal,
                    ) {
                    }

                    fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
                        None
                    }

                    fn poll_durable_report(
                        &mut self,
                    ) -> Option<symbiote_runtime::WorkerReport<String>> {
                        None
                    }

                    fn poll_sequenced_report(
                        &mut self,
                    ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
                        None
                    }

                    fn acknowledge_report(&mut self, _job: symbiote_kernel::JobId) {}

                    fn unacknowledged_report(
                        &self,
                    ) -> Option<symbiote_runtime::WorkerReport<String>> {
                        None
                    }

                    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
                        None
                    }

                    fn job_ownership(
                        &self,
                        _job: symbiote_kernel::JobId,
                    ) -> symbiote_runtime::WorkerJobOwnership {
                        symbiote_runtime::WorkerJobOwnership::Unknown
                    }

                    fn next_job_deadline(
                        &self,
                        _target: symbiote_runtime::JobDeadlineTarget,
                    ) -> Option<symbiote_kernel::EpochMillis> {
                        None
                    }

                    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                        None
                    }

                    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
                        None
                    }

                    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
                        symbiote_runtime::WorkerRetentionState::Clean
                    }

                    fn verify_session_binding(
                        &self,
                        expected: symbiote_runtime::SessionBinding,
                    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                        symbiote_runtime::verify_worker_session_binding(
                            self.session_binding(),
                            self.retention_state(),
                            expected,
                        )
                    }

                    fn bind_session(
                        &mut self,
                        _binding: symbiote_runtime::SessionBinding,
                    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                        Ok(())
                    }

                    fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
                        None
                    }

                    fn verify_session_binding_with_context(
                        &self,
                        expected: symbiote_runtime::SessionBinding,
                        _expected_initial_context: &symbiote_runtime::Context<String>,
                    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                        self.verify_session_binding(expected)
                    }

                    fn bind_session_with_context(
                        &mut self,
                        binding: symbiote_runtime::SessionBinding,
                        _initial_context: &symbiote_runtime::Context<String>,
                    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                        self.bind_session(binding)
                    }

                    fn restore_job_report_cursor(
                        &mut self,
                        _job: symbiote_kernel::JobId,
                        _cursor: symbiote_runtime::JobReportCursor,
                    ) {
                    }

                    fn deliver_steering_guidance(
                        &mut self,
                        _job: symbiote_kernel::JobId,
                        _guidance: &[symbiote_runtime::SteeringGuidance],
                    ) {
                    }
                }

                let mut wf_wf = symbiote_atlas::sequence(vec![crate::CAP_PLAN]).ok();
                if let Some(wf) = wf_wf.take() {
                    let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                        rec_store,
                        symbiote_atlas::InMemoryPatternCatalog::new(),
                        SilentSeedWorker,
                        symbiote_runtime::DeterministicEnv::new(),
                        symbiote_scheduler::SchedulerPolicy::new(
                            symbiote_scheduler::Capacity::const_new::<1>(),
                            symbiote_scheduler::CausalFifoRanker,
                        ),
                        rec_ctxs,
                        rec_ctx_log,
                    );
                    if let Ok(ctx) = symbiote_context::Context::try_new(vec!["g".to_owned()]) {
                        drop(coord.start_session(
                            symbiote_kernel::SessionId::const_new::<1>(),
                            wf,
                            ctx,
                            symbiote_petri::GuardTag::const_new::<1>(),
                        ));
                        drop(coord.tick());
                        drop(coord.tick());
                        drop(coord.mark_in_doubt(symbiote_kernel::JobId::const_new::<1>()));
                    }
                }
                if let Ok(rec_ok_cmd) = parse_cli_args([
                    "reconcile",
                    "--state-dir",
                    &rec_dir.to_string_lossy(),
                    "--all",
                    "--evidence",
                    "confirmed dead",
                    "--json",
                ]) {
                    let rec_res = execute_command_with_ports(
                        &rec_ok_cmd,
                        UnifiedPropRunner::new(None, 0),
                        test_env_empty,
                        &clock,
                        &temp_id,
                        &drain_wait,
                    );
                    prop_assert!(rec_res.is_ok(), "reconcile failed: {rec_res:?}");
                }
            }

            // System CLI entry points: run_cli, run_cli_with_progress, run_cli_os_with_progress,
            // run_cli_os_with_progress_and_interrupt (including RunPlan DryRun, RunPlan Execute with
            // interrupt=true -> emits containment + steering + interrupted progress lines, and Run)
            let schema_out = run_cli(vec!["schema".to_owned()]);
            prop_assert!(schema_out.is_ok());
            let mut progress_lines: Vec<String> = Vec::new();
            let dry_cli_out = run_cli_with_progress(
                vec!["run-plan".to_owned(), plan.to_string_lossy().into_owned(), "--dry-run".to_owned()],
                |line| progress_lines.push(line.to_owned()),
            );
            prop_assert!(dry_cli_out.is_ok());
            prop_assert!(progress_lines.is_empty());

            let os_schema = run_cli_os_with_progress(
                vec![OsString::from("schema")],
                |line| progress_lines.push(line.to_owned()),
            );
            prop_assert!(os_schema.is_ok());

            let interrupted = AtomicBool::new(true);
            let mut exec_lines: Vec<String> = Vec::new();
            let exec_int_out = run_cli_os_with_progress_and_interrupt(
                vec![
                    OsString::from("run-plan"),
                    OsString::from(plan.to_string_lossy().as_ref()),
                    OsString::from("--provider"),
                    OsString::from("agy"),
                    OsString::from("--poll-ms"),
                    OsString::from("1"),
                ],
                &interrupted,
                |line| exec_lines.push(line.to_owned()),
            );
            prop_assert!(exec_int_out.is_err());
            prop_assert!(exec_lines.len() >= 2);
            prop_assert!(exec_lines[0].contains("process_containment"));

            let mut run_lines: Vec<String> = Vec::new();
            let overlong_url = format!("https://example.org/{}", "a".repeat(2025));
            let run_err = run_cli_os_with_progress_and_interrupt(
                vec![
                    OsString::from("run"),
                    OsString::from("--provider"),
                    OsString::from("openresponses"),
                    OsString::from("--goal"),
                    OsString::from("g"),
                    OsString::from("--base-url"),
                    OsString::from(overlong_url),
                    OsString::from("--model"),
                    OsString::from("m"),
                ],
                &AtomicBool::new(false),
                |line| run_lines.push(line.to_owned()),
            );
            prop_assert!(
                matches!(run_err, Err(AppError::InvalidConfig { field: "base_url", .. })),
                "unexpected result: {run_err:?}"
            );
            prop_assert_eq!(run_lines.len(), 1);
            prop_assert!(run_lines[0].contains("process_containment"));

            // Also cover system_env_var lookup directly (present or absent key)
            let missing_env = system_env_var("SYMBIOTE_PROP_NONEXISTENT_ENV_KEY_987654");
            prop_assert_eq!(missing_env, None);

            // Cover Demo/RunPlan text output parse check
            if let Ok(CliCommand::Schema) = parse_cli_args(vec!["schema".to_owned()]) {
                let parsed: Result<Value, _> = serde_json::from_str(&crate::format_provider_schema());
                prop_assert!(parsed.is_ok());
            }

            // Cover CliCommand::Watch dispatch via execute_command_with_ports (Ok and Err)
            let w_scratch = tmp.join("watch-scratch");
            let w_scratch_str = w_scratch.to_string_lossy().into_owned();
            if let Ok(w_cmd) = parse_cli_args([
                "watch",
                "--scratch-dir",
                &w_scratch_str,
                "--max-passes",
                "1",
                "--once",
                "--json",
            ]) {
                let w_clock = Arc::new(symbiote_runtime::ManualClock::new());
                let w_temp = Arc::new(symbiote_runtime::ManualTempIdPort::new(
                    tmp.clone(),
                    core::num::NonZeroU32::MIN,
                ));
                let w_drain = Arc::new(symbiote_runtime::ManualDrainWait::new(Arc::clone(&w_clock)));
                let mut w_ok_runner = symbiote_adapter_cli::FakeProcessRunner::new();
                w_ok_runner.push_stdout(format!("{}\n", tmp.join("common-git").display()));
                w_ok_runner.push_stdout("0123456789abcdef0123456789abcdef01234567\n");
                w_ok_runner.push_stdout("");
                w_ok_runner.push_stdout("ok");
                w_ok_runner.push_stdout("");
                w_ok_runner.push_stdout("");
                let w_ok = execute_command_with_ports(
                    &w_cmd,
                    w_ok_runner,
                    |_| None,
                    w_clock.as_ref(),
                    w_temp.as_ref(),
                    w_drain.as_ref(),
                );
                prop_assert!(w_ok.is_ok());

                let mut w_err_runner = symbiote_adapter_cli::FakeProcessRunner::new();
                w_err_runner.push_stdout(format!("{}\n", tmp.join("common-git").display()));
                w_err_runner.push_stdout("invalid-oid");
                let w_err = execute_command_with_ports(
                    &w_cmd,
                    w_err_runner,
                    |_| None,
                    w_clock.as_ref(),
                    w_temp.as_ref(),
                    w_drain.as_ref(),
                );
                prop_assert!(w_err.is_err());
            }

            // Cover CliCommand::Review dispatch through execute_command_with (Ok and Err)
            let pack_dir = tmp.join("prop-pack");
            let rubrics_dir = pack_dir.join("rubrics");
            drop(fs::create_dir_all(&rubrics_dir));
            drop(fs::write(rubrics_dir.join("l1.md"), "# L1\n"));
            let pack_file = pack_dir.join("babl-f.pack.yaml");
            drop(fs::write(
                &pack_file,
                concat!(
                    "schema_version: 1\n",
                    "pack_id: prop-pack\n",
                    "version: \"1.0.0\"\n",
                    "authority_order: [owner]\n",
                    "hard_constraints:\n",
                    "  - id: no-unsafe\n",
                    "    rule: \"Forbid `unsafe`.\"\n",
                    "    detector: rust-hygiene\n",
                    "stratified_rubrics:\n",
                    "  L1:\n",
                    "    label: \"L1\"\n",
                    "    files: [rubrics/l1.md]\n",
                    "detectors: []\n",
                    "cross_review:\n",
                    "  mode: read-only\n",
                    "  isolation: revision-pinned-range\n",
                    "  disallowed_actions: [edit-files]\n",
                ),
            ));
            if let Ok(rev_cmd) = parse_cli_args([
                "review",
                "--pack",
                &pack_file.to_string_lossy(),
                "--rev",
                "main..HEAD",
                "--stratum",
                "L1",
                "--json",
            ]) {
                let mut rev_runner = UnifiedPropRunner::new(None, 0);
                rev_runner.push_stdout("0123456789abcdef0123456789abcdef01234567\n".to_owned());
                rev_runner.push_stdout("fedcba9876543210fedcba9876543210fedcba98\n".to_owned());
                rev_runner.push_stdout(String::new());
                rev_runner.push_stdout(String::new());
                let ok_out = execute_command_with(&rev_cmd, rev_runner, |_| None);
                prop_assert!(ok_out.is_ok());
                let mut bad_runner = UnifiedPropRunner::new(None, 0);
                bad_runner.push_stdout("invalid-oid\n".to_owned());
                let err_out = execute_command_with(&rev_cmd, bad_runner, |_| None);
                prop_assert!(err_out.is_err());
            }

            // Cover CliCommand::BablF dispatch through execute_command_with (Ok and Err)
            let babl_file = tmp.join("babl.jsonl");
            drop(fs::write(&babl_file, ""));
            if let Ok(babl_cmd) = parse_cli_args([
                "babl-f",
                "report",
                "--signal-log",
                &babl_file.to_string_lossy(),
                "--json",
            ]) {
                let ok_babl = execute_command_with(&babl_cmd, UnifiedPropRunner::new(None, 0), |_| None);
                prop_assert!(ok_babl.is_ok());
                if let crate::CliCommand::BablF(ref inner) = babl_cmd {
                    prop_assert!(crate::execute_babl_f(inner).is_ok());
                }
            }
            if let Ok(babl_missing) = parse_cli_args([
                "babl-f",
                "report",
                "--signal-log",
                &tmp.join("absent.jsonl").to_string_lossy(),
            ]) {
                let err_babl = execute_command_with(
                    &babl_missing,
                    UnifiedPropRunner::new(None, 0),
                    |_| None,
                );
                prop_assert!(err_babl.is_err());
            }

            let _ = OutputFormat::Text;
            drop(fs::remove_dir_all(&tmp));
        }
    }
}
