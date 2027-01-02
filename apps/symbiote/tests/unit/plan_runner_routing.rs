mod render_task_instructions {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;
    use symbiote::{
        AppError, CliCommand, ExecutionMode, PlanPath, build_plan_router,
        execute_plan_with_spawner, parse_cli_args,
    };
    use symbiote_adapter_cli::{
        CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
        TaskRoute, TaskRouteKey,
    };
    use symbiote_plan::{
        PlanFilter, PlanTask, TaskBranch, TaskDescription, TaskGraph, TaskId, TaskStatus, TaskTitle,
    };

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct OwnedDir(PathBuf);

    impl OwnedDir {
        fn new(label: &str) -> Self {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("symbiote-rti-unit-{label}-{}-{seq}", std::process::id()));
            assert!(fs::create_dir(&dir).is_ok());
            Self(dir)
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

    #[test]
    fn renders_all_optional_fields_and_plain_or_quoted_descriptions() {
        let dir = OwnedDir::new("fields");
        let plan_file = dir.0.join("plan.yaml");
        assert!(fs::write(&plan_file, "tasks: []\n").is_ok());
        let plan_path =
            PlanPath::try_new(plan_file.to_string_lossy().into_owned()).expect("plan path");

        let dep1 = TaskId::try_new("T-DEP-1".to_owned()).expect("dep1");
        let dep2 = TaskId::try_new("T-DEP-2".to_owned()).expect("dep2");
        let main_id = TaskId::try_new("T-MAIN".to_owned()).expect("main");

        let bare = PlanTask::new(
            dep1.clone(),
            TaskTitle::try_new("Bare task".to_owned()).expect("title"),
            TaskStatus::Pending,
        );
        let plain_desc = PlanTask::new(
            dep2.clone(),
            TaskTitle::try_new("Plain task".to_owned()).expect("title"),
            TaskStatus::Pending,
        )
        .with_description(
            TaskDescription::try_new(r"Handle a\0b literally".to_owned()).expect("desc"),
        );
        let quoted_desc = PlanTask::new(
            main_id,
            TaskTitle::try_new("Escaped task".to_owned()).expect("title"),
            TaskStatus::Pending,
        )
        .with_description(
            TaskDescription::try_new("Handle a\0b and \\0 and \x1b".to_owned()).expect("desc"),
        )
        .with_depends_on(vec![dep1, dep2])
        .with_git_branch(TaskBranch::try_new("dkubb/fix/nul".to_owned()).expect("branch"));

        let routed =
            route_instructions(&plan_path, vec![bare, plain_desc, quoted_desc]).expect("routed");
        assert_eq!(routed.len(), 3);
        for (id, prompt) in &routed {
            assert!(prompt.contains("Complete this bounded task"));
            assert!(!prompt.contains("Attempt:"));
            match id.as_str() {
                "T-DEP-1" => {
                    assert!(
                        prompt.starts_with(
                            "Execute Symbiote plan task `T-DEP-1`.\nTitle: Bare task\n"
                        )
                    );
                    assert!(!prompt.contains("Description"));
                    assert!(prompt.contains("Depends on: none\n"));
                    assert!(!prompt.contains("Git branch:"));
                }
                "T-DEP-2" => {
                    assert!(prompt.contains("Description: Handle a\\0b literally\n"));
                    assert!(!prompt.contains("Description (quoted):"));
                    assert!(prompt.contains("Depends on: none\n"));
                }
                "T-MAIN" => {
                    assert!(prompt.contains(
                        "Description (quoted): \"Handle a\\0b and \\\\0 and \\u{001b}\"\n"
                    ));
                    assert!(!prompt.contains('\0'));
                    assert!(prompt.contains("Depends on: T-DEP-1, T-DEP-2\n"));
                    assert!(prompt.contains("Git branch: dkubb/fix/nul\n"));
                }
                _ => {}
            }
        }
    }

    #[test]
    fn renders_first_and_retry_attempts_and_rejects_post_encoding_overflow() {
        let dir = OwnedDir::new("gated");
        let plan_file = dir.0.join("plan.yaml");
        let state_dir = dir.0.join("state");
        assert!(
            fs::write(
                &plan_file,
                "tasks:\n- id: T-GATE\n  title: Gated task\n  status: pending\n",
            )
            .is_ok()
        );
        let plan_s = plan_file.to_string_lossy().into_owned();
        let state_s = state_dir.to_string_lossy().into_owned();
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
        ])
        .expect("parse cli");
        let CliCommand::RunPlan(options) = cmd else {
            assert!(matches!(cmd, CliCommand::RunPlan(_)));
            return;
        };
        let mut prompts = Vec::new();
        let spawner = GateCaptureSpawner { prompts: &mut prompts, gate_calls: 0 };
        let res = execute_plan_with_spawner(&options, spawner, |_| {}, |_| {});
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].contains(
            "Attempt: 1 of 2. Reporting outcome 1 routes to external verification gates.\n"
        ));
        assert!(
            prompts[1].contains("Attempt: 2 of 2. Previous external verification gates failed")
        );

        // Both 16_346 (bare instructions <= 131_072, wrapped full prompt > 131_072) and
        // 16_384 (bare instructions > 131_072) must fail closed during preflight routing.
        let plan_path = PlanPath::try_new(plan_s).expect("plan path");
        for count in [16_346usize, 16_384usize] {
            let huge = PlanTask::new(
                TaskId::try_new("T-HUGE".to_owned()).expect("id"),
                TaskTitle::try_new("Huge controls".to_owned()).expect("title"),
                TaskStatus::Pending,
            )
            .with_description(TaskDescription::try_new("\x01".repeat(count)).expect("desc"));
            let err = route_instructions(&plan_path, vec![huge])
                .expect_err("post-encoding prompt overflow must fail closed");
            assert!(matches!(err, AppError::InvalidConfig { field: "instructions", .. }));
        }
    }

    struct ProviderPromptSpawner<'a> {
        spawns: &'a mut Vec<usize>,
    }

    impl ProcessSpawner for ProviderPromptSpawner<'_> {
        type Handle = ReadyHandle;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            if let Some(prompt) =
                spec.args.as_slice().iter().find_map(|arg| arg.strip_prefix("--print="))
            {
                self.spawns.push(prompt.len());
                let payload = json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": [] }
                })
                .to_string();
                return Ok(ReadyHandle(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    payload,
                    String::new(),
                ))));
            }
            self.spawns.push(spec.stdin.as_str().len());
            let payload = r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[]}"}}"#.to_owned();
            Ok(ReadyHandle(Some(ProcessOutput::new(ProcessExit::SUCCESS, payload, String::new()))))
        }
    }

    fn yaml_description_for_delta(delta: usize) -> String {
        let extra_ctrl = delta / 8;
        let extra_ascii = delta % 8;
        let mut out = String::with_capacity(2 + extra_ctrl * 2 + extra_ascii);
        out.push_str(r"\a");
        for _ in 0..extra_ctrl {
            out.push_str(r"\a");
        }
        for _ in 0..extra_ascii {
            out.push('a');
        }
        out
    }

    #[test]
    fn enforces_agy_131063_preflight_limit_while_preserving_codex_131072() {
        let dir = OwnedDir::new("agy-preflight");
        let plan_file = dir.0.join("plan.yaml");
        let plan_s = plan_file.to_string_lossy().into_owned();

        let probe_yaml =
            "tasks:\n- id: T-1\n  title: Sized\n  description: \"\\a\"\n  status: pending\n";
        assert!(fs::write(&plan_file, probe_yaml).is_ok());
        let agy_cmd = parse_cli_args(["run-plan", &plan_s, "--provider", "agy"]).expect("agy cli");
        let CliCommand::RunPlan(agy_opts) = agy_cmd else {
            assert!(matches!(agy_cmd, CliCommand::RunPlan(_)));
            return;
        };
        let codex_cmd =
            parse_cli_args(["run-plan", &plan_s, "--provider", "codex"]).expect("codex cli");
        let CliCommand::RunPlan(codex_opts) = codex_cmd else {
            assert!(matches!(codex_cmd, CliCommand::RunPlan(_)));
            return;
        };

        let mut agy_probe_spawns = Vec::new();
        assert!(
            execute_plan_with_spawner(
                &agy_opts,
                ProviderPromptSpawner { spawns: &mut agy_probe_spawns },
                |_| {},
                |_| {},
            )
            .is_ok()
        );
        assert_eq!(agy_probe_spawns.len(), 1);
        // Preflight uses worst-case MAX_JOB_ID (19 decimal digits) vs JobId(1) (1 digit).
        let job_id_delta = symbiote_kernel::MAX_JOB_ID.to_string().len() - 1;
        let base_preflight_len = agy_probe_spawns[0] + job_id_delta;

        // Exact 131_063-byte agy preflight succeeds.
        let exact_desc = yaml_description_for_delta(
            symbiote_adapter_cli::MAX_AGY_PRINT_PROMPT_BYTES - base_preflight_len,
        );
        let exact_yaml = format!(
            "tasks:\n- id: T-1\n  title: Sized\n  description: \"{exact_desc}\"\n  status: pending\n"
        );
        assert!(fs::write(&plan_file, exact_yaml).is_ok());
        let mut exact_spawns = Vec::new();
        assert!(
            execute_plan_with_spawner(
                &agy_opts,
                ProviderPromptSpawner { spawns: &mut exact_spawns },
                |_| {},
                |_| {},
            )
            .is_ok()
        );
        assert_eq!(exact_spawns.len(), 1);

        // 131_064-byte agy preflight fails closed before any process spawn.
        let over_desc = format!("{exact_desc}a");
        let over_yaml = format!(
            "tasks:\n- id: T-1\n  title: Sized\n  description: \"{over_desc}\"\n  status: pending\n"
        );
        assert!(fs::write(&plan_file, over_yaml).is_ok());
        let mut over_spawns = Vec::new();
        let over_err = execute_plan_with_spawner(
            &agy_opts,
            ProviderPromptSpawner { spawns: &mut over_spawns },
            |_| {},
            |_| {},
        )
        .expect_err("131064-byte agy plan preflight must fail closed");
        assert!(matches!(over_err, AppError::InvalidConfig { field: "instructions", .. }));
        assert_eq!(over_spawns, [0usize; 0]);

        // Codex preserves the full 131_072-byte stdin prompt budget.
        let mut codex_probe_spawns = Vec::new();
        assert!(fs::write(&plan_file, probe_yaml).is_ok());
        assert!(
            execute_plan_with_spawner(
                &codex_opts,
                ProviderPromptSpawner { spawns: &mut codex_probe_spawns },
                |_| {},
                |_| {},
            )
            .is_ok()
        );
        let codex_base_preflight_len = codex_probe_spawns[0] + job_id_delta;
        let codex_desc = yaml_description_for_delta(
            symbiote_adapter_cli::MAX_PROMPT_BYTES - codex_base_preflight_len,
        );
        let codex_yaml = format!(
            "tasks:\n- id: T-1\n  title: Sized\n  description: \"{codex_desc}\"\n  status: pending\n"
        );
        assert!(fs::write(&plan_file, codex_yaml).is_ok());
        let mut codex_spawns = Vec::new();
        assert!(
            execute_plan_with_spawner(
                &codex_opts,
                ProviderPromptSpawner { spawns: &mut codex_spawns },
                |_| {},
                |_| {},
            )
            .is_ok()
        );
        assert_eq!(codex_spawns.len(), 1);
    }
}

mod build_plan_router {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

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
        fn new(label: &str) -> Self {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("symbiote-bpr-unit-{label}-{}-{seq}", std::process::id()));
            assert!(fs::create_dir(&dir).is_ok());
            Self(dir)
        }
    }

    impl Drop for OwnedDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn build_chain_tasks(chain_len: usize, final_description: &str) -> Vec<PlanTask> {
        let mut tasks = Vec::with_capacity(chain_len);
        for index in 1..=chain_len {
            let id = TaskId::try_new(format!("T-{index}")).expect("task id");
            let title = TaskTitle::try_new(format!("Task {index}")).expect("title");
            let mut task = PlanTask::new(id, title, TaskStatus::Pending);
            if index > 1 {
                let dep = TaskId::try_new(format!("T-{}", index - 1)).expect("dep id");
                task = task.with_depends_on(vec![dep]);
            }
            if index == chain_len {
                task = task.with_description(
                    TaskDescription::try_new(final_description.to_owned()).expect("desc"),
                );
            }
            tasks.push(task);
        }
        tasks
    }

    fn rendered_len_for_final_task(
        plan_path: &PlanPath,
        chain_len: usize,
        final_description: &str,
        job_id: JobId,
    ) -> usize {
        let graph =
            TaskGraph::try_new(build_chain_tasks(chain_len, final_description)).expect("graph");
        let compiled = graph.compile(PlanFilter::All).expect("compile");
        let (router, steps) =
            build_plan_router(plan_path, &compiled, ExecutionMode::DryRun).expect("probe route");
        let final_step = steps
            .iter()
            .find(|step| step.task_id().map(TaskId::as_str) == Some(&format!("T-{chain_len}")))
            .expect("final step");
        let key = TaskRouteKey::root(final_step.transition_id(), final_step.capability_id());
        let instructions = match router.get(key) {
            Some(TaskRoute::Cli(route)) => route.instructions(),
            _ => None,
        }
        .expect("CLI route instructions for final task");
        let job = DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: final_step.transition_id(),
            input: EffectiveInput::new(final_step.capability_id(), Context::empty()),
            deadline_epoch_ms: None,
        };
        let mut rendered = render_routed_job_prompt_for_profile(
            &job,
            &[],
            Some(instructions),
            ResponseSchemaProfile::Standard,
        );
        AnswerRule::DoneOrNotDone.append_to(&mut rendered);
        rendered.len()
    }

    fn description_for_exact_prompt_len(
        plan_path: &PlanPath,
        chain_len: usize,
        target_job_id: JobId,
        target_len: usize,
    ) -> String {
        let base_len = rendered_len_for_final_task(plan_path, chain_len, "\x01", target_job_id);
        assert!(target_len > base_len, "target_len {target_len} must exceed base_len {base_len}");
        let delta = target_len - base_len;
        let extra_ctrl = delta / 8;
        let extra_ascii = delta % 8;
        let mut desc = String::with_capacity(1 + extra_ctrl + extra_ascii);
        for _ in 0..=extra_ctrl {
            desc.push('\x01');
        }
        for _ in 0..extra_ascii {
            desc.push('a');
        }
        desc
    }

    #[test]
    fn budgets_worst_case_job_id_decimal_width_across_ten_task_chain() {
        let dir = OwnedDir::new("job-width");
        let plan_file = dir.0.join("plan.yaml");
        assert!(fs::write(&plan_file, "tasks: []\n").is_ok());
        let plan_path =
            PlanPath::try_new(plan_file.to_string_lossy().into_owned()).expect("plan path");

        let max_job_id = JobId::MAX;

        // Exact worst-case 19-digit JobId boundary (131,072 bytes) succeeds.
        let exact_max_desc =
            description_for_exact_prompt_len(&plan_path, 10, max_job_id, MAX_PROMPT_BYTES);
        let exact_graph =
            TaskGraph::try_new(build_chain_tasks(10, &exact_max_desc)).expect("valid graph");
        let exact_compiled = exact_graph.compile(PlanFilter::All).expect("compile");
        assert!(build_plan_router(&plan_path, &exact_compiled, ExecutionMode::DryRun).is_ok());
        assert_eq!(
            rendered_len_for_final_task(&plan_path, 10, &exact_max_desc, max_job_id),
            MAX_PROMPT_BYTES
        );

        // One byte past the worst-case 19-digit JobId boundary (131,073 bytes) fails closed.
        let plus_one_desc = format!("{exact_max_desc}a");
        let plus_one_graph =
            TaskGraph::try_new(build_chain_tasks(10, &plus_one_desc)).expect("valid graph");
        let plus_one_compiled = plus_one_graph.compile(PlanFilter::All).expect("compile");
        let plus_one_err = build_plan_router(&plan_path, &plus_one_compiled, ExecutionMode::DryRun)
            .expect_err("one byte over worst-case JobId budget must fail closed");
        assert!(matches!(plus_one_err, AppError::InvalidConfig { field: "instructions", .. }));

        // A 10-task chain sized to 131,072 bytes under JobId(1) overflows at JobId(10) (131,073)
        // and must fail closed during routing preflight.
        let job_one_exact = description_for_exact_prompt_len(
            &plan_path,
            10,
            JobId::const_new::<1>(),
            MAX_PROMPT_BYTES,
        );
        let overflow_graph =
            TaskGraph::try_new(build_chain_tasks(10, &job_one_exact)).expect("valid graph");
        let overflow_compiled = overflow_graph.compile(PlanFilter::All).expect("compile");
        let overflow_err = build_plan_router(&plan_path, &overflow_compiled, ExecutionMode::DryRun)
            .expect_err("JobId(10) decimal-width overflow must fail closed");
        assert!(matches!(overflow_err, AppError::InvalidConfig { field: "instructions", .. }));
    }
}
