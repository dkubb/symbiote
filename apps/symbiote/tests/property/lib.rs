use proptest::prelude::*;
#[cfg(feature = "sim")]
use serde_json::Value;
use symbiote_adapter_cli::FakeProcessRunner;

use super::{execute_command_with, parse_cli_args};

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
            let shared = SharedProcessRunner::new(fake);
            let provider = if use_codex { "codex" } else { "agy" };
            let parsed = parse_cli_args(["run", "--provider", provider, "--goal", "g"]);
            prop_assert!(parsed.is_ok());
            if let Ok(cmd) = parsed {
                let res = execute_command_with(&cmd, shared.clone(), |_| None);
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

mod execute_plan_with_spawner {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{FakeProcessRunner, ThreadedProcessSpawner};

    use super::super::{
        CatalogMode, CliExecutionMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks,
        OutputFormat, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions,
        execute_plan_with_spawner,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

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
                    liveness_timeout_secs: None,
                    build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                    gate_config: None,
                    format: OutputFormat::Json,
                };
                let out = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                );
                prop_assert!(out.is_err());
            }
        }
    }
}
