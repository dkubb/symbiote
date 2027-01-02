mod render_task_instructions {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;
    use serde_json::json;
    use symbiote::{
        AppError, CliCommand, ExecutionMode, PlanPath, build_plan_router,
        execute_plan_with_spawner_and_clock, parse_cli_args,
    };
    use symbiote_adapter_cli::{
        CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
        TaskRoute, TaskRouteKey,
    };
    use symbiote_plan::{
        PlanFilter, PlanTask, TaskBranch, TaskDescription, TaskGraph, TaskId, TaskStatus, TaskTitle,
    };
    use symbiote_runtime::ManualClock;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct OwnedDir(PathBuf);

    impl OwnedDir {
        fn new() -> Result<Self, std::io::Error> {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("symbiote-rti-prop-{}-{seq}", std::process::id()));
            fs::create_dir(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for OwnedDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    struct ReadyHandle(Option<ProcessOutput>);

    impl SpawnedProcess for ReadyHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(self.0.take())
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.0 = None;
            Ok(())
        }
    }

    struct GateCaptureSpawner<'a> {
        prompts: &'a mut Vec<String>,
        gate_calls: usize,
    }

    impl ProcessSpawner for GateCaptureSpawner<'_> {
        type Handle = ReadyHandle;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            if let Some(prompt) =
                spec.args.as_slice().iter().find_map(|arg| arg.strip_prefix("--print="))
            {
                self.prompts.push(prompt.to_owned());
                let payload = json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": ["ok"] }
                })
                .to_string();
                return Ok(ReadyHandle(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    payload,
                    String::new(),
                ))));
            }
            self.gate_calls += 1;
            let exit =
                if self.gate_calls == 1 { ProcessExit::Signaled } else { ProcessExit::SUCCESS };
            Ok(ReadyHandle(Some(ProcessOutput::new(exit, String::new(), "gate fail".to_owned()))))
        }
    }

    fn route_instructions(
        plan_path: &PlanPath,
        tasks: Vec<PlanTask>,
    ) -> Result<Vec<(String, String)>, AppError> {
        let graph = TaskGraph::try_new(tasks).expect("valid graph");
        let compiled = graph.compile(PlanFilter::All).expect("compile");
        let (router, steps) = build_plan_router(plan_path, &compiled, ExecutionMode::DryRun)?;
        let mut out = Vec::new();
        for step in steps.iter() {
            let key = TaskRouteKey::root(step.transition_id(), step.capability_id());
            if let Some(TaskRoute::Cli(route)) = router.get(key)
                && let Some(task_id) = step.task_id()
            {
                let text = route.instructions().expect("instructions").as_str().to_owned();
                out.push((task_id.as_str().to_owned(), text));
            }
        }
        Ok(out)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn renders_descriptions_metadata_attempts_and_enforces_post_encoding_limit(
            prefix in "[a-zA-Z0-9]{1,8}",
            suffix in "[a-zA-Z0-9]{1,8}",
            ctrl_idx in 0usize..4,
            branch_name in "[a-z0-9]{1,8}",
        ) {
            let ctrl = ['\0', '\x07', '\x1b', '\u{2028}'][ctrl_idx];
            let Ok(dir) = OwnedDir::new() else {
                return Err(TestCaseError::fail("temp dir"));
            };
            let plan_file = dir.0.join("plan.yaml");
            let state_dir = dir.0.join("state");
            let yaml = format!(
                "tasks:\n- id: T-CTRL\n  title: Ctrl task\n  description: \"{prefix}\\0{suffix}\"\n  status: pending\n"
            );
            prop_assert!(fs::write(&plan_file, yaml).is_ok());
            let plan_s = plan_file.to_string_lossy().into_owned();
            let state_s = state_dir.to_string_lossy().into_owned();
            let Ok(plan_path) = PlanPath::try_new(plan_s.clone()) else {
                return Err(TestCaseError::fail("plan path"));
            };

            let raw_plain = format!("{prefix}\\0{suffix}");
            let raw_ctrl = format!("{prefix}{ctrl}{suffix}");
            let (Ok(dep_id), Ok(main_id), Ok(title), Ok(desc_plain), Ok(desc_ctrl), Ok(branch)) = (
                TaskId::try_new("T-DEP".to_owned()),
                TaskId::try_new("T-MAIN".to_owned()),
                TaskTitle::try_new("Task title".to_owned()),
                TaskDescription::try_new(raw_plain.clone()),
                TaskDescription::try_new(raw_ctrl),
                TaskBranch::try_new(branch_name.clone()),
            ) else {
                return Err(TestCaseError::fail("domain setup"));
            };

            let dep_task = PlanTask::new(dep_id.clone(), title.clone(), TaskStatus::Pending);
            let plain_task = PlanTask::new(main_id.clone(), title.clone(), TaskStatus::Pending)
                .with_description(desc_plain)
                .with_depends_on(vec![dep_id])
                .with_git_branch(branch);
            let routed_plain = route_instructions(&plan_path, vec![dep_task, plain_task]);
            prop_assert!(routed_plain.is_ok());
            if let Ok(items) = routed_plain {
                for (id, s) in items {
                    if id == "T-DEP" {
                        prop_assert!(!s.contains("Description"));
                        prop_assert!(s.contains("Depends on: none\n"));
                        prop_assert!(!s.contains("Git branch:"));
                    } else {
                        let expected_desc = format!("Description: {raw_plain}\n");
                        let expected_branch = format!("Git branch: {branch_name}\n");
                        prop_assert!(s.contains(&expected_desc));
                        prop_assert!(!s.contains("Description (quoted):"));
                        prop_assert!(s.contains("Depends on: T-DEP\n"));
                        prop_assert!(s.contains(&expected_branch));
                    }
                    prop_assert!(!s.contains("Attempt:"));
                }
            }

            let ctrl_task = PlanTask::new(main_id, title.clone(), TaskStatus::Pending)
                .with_description(desc_ctrl);
            let routed_ctrl = route_instructions(&plan_path, vec![ctrl_task]);
            prop_assert!(routed_ctrl.is_ok());
            if let Ok(items) = routed_ctrl {
                let s = &items[0].1;
                prop_assert!(s.contains("Description (quoted): \""));
                prop_assert!(!s.contains('\0'));
                prop_assert!(s.contains(&prefix) && s.contains(&suffix));
            }

            let cmd = parse_cli_args([
                "run-plan",
                &plan_s,
                "--provider",
                "agy",
                "--state-dir",
                &state_s,
                "--gate-cmd",
                "check-gate",
                "--max-task-tries",
                "2",
            ]);
            prop_assert!(cmd.is_ok());
            if let Ok(CliCommand::RunPlan(options)) = cmd {
                let mut prompts = Vec::new();
                let spawner = GateCaptureSpawner { prompts: &mut prompts, gate_calls: 0 };
                let clock = ManualClock::new();
                let run_res = execute_plan_with_spawner_and_clock(
                    &options,
                    spawner,
                    &clock,
                    |_| {},
                    |_| {},
                );
                prop_assert!(run_res.is_ok());
                prop_assert_eq!(prompts.len(), 2);
                prop_assert!(prompts[0].contains("Attempt: 1 of 2. Reporting outcome 1"));
                prop_assert!(prompts[1].contains("Attempt: 2 of 2. Previous external"));
                prop_assert!(!prompts[0].contains('\0'));
                prop_assert!(!prompts[1].contains('\0'));
            }

            for count in [16_346usize, 16_384usize] {
                if let (Ok(huge_id), Ok(huge_desc)) = (
                    TaskId::try_new("T-HUGE".to_owned()),
                    TaskDescription::try_new("\x01".repeat(count)),
                ) {
                    let huge_task = PlanTask::new(huge_id, title.clone(), TaskStatus::Pending)
                        .with_description(huge_desc);
                    let overflow = route_instructions(&plan_path, vec![huge_task]);
                    let is_err = matches!(
                        overflow,
                        Err(AppError::InvalidConfig { field: "instructions", .. })
                    );
                    prop_assert!(is_err);
                }
            }
        }

        #[test]
        fn rejects_agy_preflight_past_131063_without_spawning(over_delta in 1usize..=9) {
            let Ok(dir) = OwnedDir::new() else {
                return Err(TestCaseError::fail("temp dir"));
            };
            let plan_file = dir.0.join("plan.yaml");
            let plan_s = plan_file.to_string_lossy().into_owned();
            let probe_yaml =
                "tasks:\n- id: T-1\n  title: Sized\n  description: \"\\a\"\n  status: pending\n";
            prop_assert!(fs::write(&plan_file, probe_yaml).is_ok());
            let Ok(CliCommand::RunPlan(agy_opts)) =
                parse_cli_args(["run-plan", &plan_s, "--provider", "agy"])
            else {
                return Err(TestCaseError::fail("agy cli"));
            };
            let mut probe_prompts = Vec::new();
            let clock = ManualClock::new();
            let probe_res = execute_plan_with_spawner_and_clock(
                &agy_opts,
                GateCaptureSpawner { prompts: &mut probe_prompts, gate_calls: 0 },
                &clock,
                |_| {},
                |_| {},
            );
            prop_assert!(probe_res.is_ok());
            let Some(base_runtime_len) = probe_prompts.first().map(String::len) else {
                return Err(TestCaseError::fail("probe prompt"));
            };
            let job_id_delta = symbiote_kernel::MAX_JOB_ID.to_string().len() - 1;
            let base_preflight_len = base_runtime_len + job_id_delta;
            let over_delta_total =
                symbiote_adapter_cli::MAX_AGY_PRINT_PROMPT_BYTES - base_preflight_len + over_delta;
            let extra_ctrl = over_delta_total / 8;
            let extra_ascii = over_delta_total % 8;
            let mut desc = String::with_capacity(2 + extra_ctrl * 2 + extra_ascii);
            desc.push_str(r"\a");
            for _ in 0..extra_ctrl {
                desc.push_str(r"\a");
            }
            for _ in 0..extra_ascii {
                desc.push('a');
            }
            let over_yaml = format!(
                "tasks:\n- id: T-1\n  title: Sized\n  description: \"{desc}\"\n  status: pending\n"
            );
            prop_assert!(fs::write(&plan_file, over_yaml).is_ok());
            let mut over_prompts = Vec::new();
            let over_res = execute_plan_with_spawner_and_clock(
                &agy_opts,
                GateCaptureSpawner { prompts: &mut over_prompts, gate_calls: 0 },
                &clock,
                |_| {},
                |_| {},
            );
            prop_assert!(
                matches!(over_res, Err(AppError::InvalidConfig { field: "instructions", .. })),
                "{over_res:?}"
            );
            prop_assert!(over_prompts.is_empty());
        }
    }
}

mod build_plan_router {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;
    use symbiote::{AppError, ExecutionMode, PlanPath, build_plan_router};
    use symbiote_adapter_cli::{
        AnswerRule, MAX_PROMPT_BYTES, ResponseSchemaProfile, TaskRoute, TaskRouteKey,
        render_routed_job_prompt_for_profile,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{JobId, ROOT_SCOPE_ID};
    use symbiote_plan::{
        PlanFilter, PlanTask, TaskDescription, TaskGraph, TaskId, TaskStatus, TaskTitle,
    };
    use symbiote_runtime::DispatchedJob;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct OwnedDir(PathBuf);

    impl OwnedDir {
        fn new() -> Result<Self, std::io::Error> {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("symbiote-bpr-prop-{}-{seq}", std::process::id()));
            fs::create_dir(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for OwnedDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn build_chain_tasks(chain_len: usize, final_description: &str) -> Result<Vec<PlanTask>, ()> {
        let mut tasks = Vec::with_capacity(chain_len);
        for index in 1..=chain_len {
            let id = TaskId::try_new(format!("T-{index}")).map_err(|_| ())?;
            let title = TaskTitle::try_new(format!("Task {index}")).map_err(|_| ())?;
            let mut task = PlanTask::new(id, title, TaskStatus::Pending);
            if index > 1 {
                let dep = TaskId::try_new(format!("T-{}", index - 1)).map_err(|_| ())?;
                task = task.with_depends_on(vec![dep]);
            }
            if index == chain_len {
                let desc =
                    TaskDescription::try_new(final_description.to_owned()).map_err(|_| ())?;
                task = task.with_description(desc);
            }
            tasks.push(task);
        }
        Ok(tasks)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn enforces_worst_case_job_id_decimal_width_budget_across_chains(
            chain_len in 10usize..=14,
            extra_bytes in 1usize..=18,
        ) {
            let Ok(dir) = OwnedDir::new() else {
                return Err(TestCaseError::fail("temp dir"));
            };
            let plan_file = dir.0.join("plan.yaml");
            prop_assert!(fs::write(&plan_file, "tasks: []\n").is_ok());
            let Ok(plan_path) = PlanPath::try_new(plan_file.to_string_lossy().into_owned()) else {
                return Err(TestCaseError::fail("plan path"));
            };

            let max_job_id = JobId::MAX;
            let Ok(probe_tasks) = build_chain_tasks(chain_len, "\x01") else {
                return Err(TestCaseError::fail("probe tasks"));
            };
            let Ok(probe_graph) = TaskGraph::try_new(probe_tasks) else {
                return Err(TestCaseError::fail("probe graph"));
            };
            let Ok(probe_compiled) = probe_graph.compile(PlanFilter::All) else {
                return Err(TestCaseError::fail("probe compile"));
            };
            let Ok((probe_router, probe_steps)) =
                build_plan_router(&plan_path, &probe_compiled, ExecutionMode::DryRun)
            else {
                return Err(TestCaseError::fail("probe route"));
            };
            let final_id = format!("T-{chain_len}");
            let Some(final_step) = probe_steps
                .iter()
                .find(|step| step.task_id().map(TaskId::as_str) == Some(final_id.as_str()))
            else {
                return Err(TestCaseError::fail("final step"));
            };
            let key = TaskRouteKey::root(final_step.transition_id(), final_step.capability_id());
            let Some(TaskRoute::Cli(route)) = probe_router.get(key) else {
                return Err(TestCaseError::fail("cli route"));
            };
            let Some(instructions) = route.instructions() else {
                return Err(TestCaseError::fail("instructions"));
            };
            let probe_job = DispatchedJob {
                job_id: max_job_id,
                scope: ROOT_SCOPE_ID,
                transition: final_step.transition_id(),
                input: EffectiveInput::new(final_step.capability_id(), Context::empty()),
                deadline_epoch_ms: None,
            };
            let mut probe_rendered = render_routed_job_prompt_for_profile(
                &probe_job,
                &[],
                Some(instructions),
                ResponseSchemaProfile::Standard,
            );
            AnswerRule::DoneOrNotDone.append_to(&mut probe_rendered);
            let delta = MAX_PROMPT_BYTES.saturating_sub(probe_rendered.len());
            let mut exact_desc = String::with_capacity(1 + (delta / 8) + (delta % 8));
            for _ in 0..=(delta / 8) {
                exact_desc.push('\x01');
            }
            for _ in 0..(delta % 8) {
                exact_desc.push('a');
            }

            let Ok(exact_tasks) = build_chain_tasks(chain_len, &exact_desc) else {
                return Err(TestCaseError::fail("exact tasks"));
            };
            let Ok(exact_graph) = TaskGraph::try_new(exact_tasks) else {
                return Err(TestCaseError::fail("exact graph"));
            };
            let Ok(exact_compiled) = exact_graph.compile(PlanFilter::All) else {
                return Err(TestCaseError::fail("exact compile"));
            };
            prop_assert!(
                build_plan_router(&plan_path, &exact_compiled, ExecutionMode::DryRun).is_ok()
            );

            let mut over_desc = exact_desc;
            for _ in 0..extra_bytes {
                over_desc.push('a');
            }
            let Ok(over_tasks) = build_chain_tasks(chain_len, &over_desc) else {
                return Err(TestCaseError::fail("over tasks"));
            };
            let Ok(over_graph) = TaskGraph::try_new(over_tasks) else {
                return Err(TestCaseError::fail("over graph"));
            };
            let Ok(over_compiled) = over_graph.compile(PlanFilter::All) else {
                return Err(TestCaseError::fail("over compile"));
            };
            let over_res = build_plan_router(&plan_path, &over_compiled, ExecutionMode::DryRun);
            let is_err = matches!(
                over_res,
                Err(AppError::InvalidConfig { field: "instructions", .. })
            );
            prop_assert!(is_err, "{over_res:?}");
        }
    }
}
