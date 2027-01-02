mod append_steering_guidance {
    use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, SteeringGuidance, WorkerPort};

    fn sample_job() -> DispatchedJob<String> {
        DispatchedJob {
            job_id: JobId::const_new::<1>(),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        }
    }

    fn rendered_agy_prompt(guidance: &[SteeringGuidance]) -> String {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
        );
        let mut worker = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
        assert_eq!(worker.dispatch_with_guidance(sample_job(), guidance), Ok(()));
        assert!(worker.poll_report().is_some());
        assert!(worker.poll_report().is_some());
        let spec = &worker.runner().recorded()[0];
        spec.args
            .as_slice()
            .iter()
            .find_map(|arg| arg.strip_prefix("--print="))
            .expect("agy --print= argument")
            .to_owned()
    }

    fn rendered_codex_prompt(guidance: &[SteeringGuidance]) -> String {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[]}"}}"#,
        );
        let mut worker = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new());
        assert_eq!(worker.dispatch_with_guidance(sample_job(), guidance), Ok(()));
        assert!(worker.poll_report().is_some());
        assert!(worker.poll_report().is_some());
        worker.runner().recorded()[0].stdin.as_str().to_owned()
    }

    #[test]
    fn omits_heading_when_empty_and_quotes_only_control_bearing_entries() {
        let bare = rendered_agy_prompt(&[]);
        assert!(!bare.contains("## Operator Steering Guidance"));

        let plain = SteeringGuidance::try_new(r"Keep \0 literal".to_owned()).expect("plain");
        let ctrl =
            SteeringGuidance::try_new("Handle a\0b and \\0 and \x1b".to_owned()).expect("ctrl");
        let steered = rendered_agy_prompt(&[plain, ctrl]);
        let expected_section = "\n\n## Operator Steering Guidance\n- Keep \\0 literal\n* (quoted) \"Handle a\\0b and \\\\0 and \\u{001b}\"\n";
        assert!(steered.ends_with(expected_section), "{steered}");
        assert!(!steered.contains('\0'));
    }

    #[test]
    fn raw_nul_and_plain_quoted_prefix_render_distinctly_for_agy_and_codex() {
        let raw_nul = SteeringGuidance::try_new("\0".to_owned()).expect("raw nul");
        let plain_quoted_like =
            SteeringGuidance::try_new(r#"(quoted) "\0""#.to_owned()).expect("plain quoted");
        let plain_star_like =
            SteeringGuidance::try_new(r#"* (quoted) "\0""#.to_owned()).expect("plain star");

        let agy_raw = rendered_agy_prompt(core::slice::from_ref(&raw_nul));
        let agy_plain = rendered_agy_prompt(core::slice::from_ref(&plain_quoted_like));
        let agy_star = rendered_agy_prompt(core::slice::from_ref(&plain_star_like));
        assert_ne!(agy_raw, agy_plain);
        assert_ne!(agy_raw, agy_star);
        assert!(agy_raw.ends_with("\n\n## Operator Steering Guidance\n* (quoted) \"\\0\"\n"));
        assert!(agy_plain.ends_with("\n\n## Operator Steering Guidance\n- (quoted) \"\\0\"\n"));
        assert!(agy_star.ends_with("\n\n## Operator Steering Guidance\n- * (quoted) \"\\0\"\n"));

        let codex_raw = rendered_codex_prompt(core::slice::from_ref(&raw_nul));
        let codex_plain = rendered_codex_prompt(core::slice::from_ref(&plain_quoted_like));
        let codex_star = rendered_codex_prompt(core::slice::from_ref(&plain_star_like));
        assert_ne!(codex_raw, codex_plain);
        assert_ne!(codex_raw, codex_star);
        assert!(codex_raw.ends_with("\n\n## Operator Steering Guidance\n* (quoted) \"\\0\"\n"));
        assert!(codex_plain.ends_with("\n\n## Operator Steering Guidance\n- (quoted) \"\\0\"\n"));
        assert!(codex_star.ends_with("\n\n## Operator Steering Guidance\n- * (quoted) \"\\0\"\n"));
    }

    #[test]
    fn multiline_plain_steering_cannot_collide_with_multi_entry_lists_for_agy_and_codex() {
        let entry_a = SteeringGuidance::try_new("a".to_owned()).expect("a");
        let entry_nul = SteeringGuidance::try_new("\0".to_owned()).expect("nul");
        let multiline_forged =
            SteeringGuidance::try_new("a\n* (quoted) \"\\0\"".to_owned()).expect("multiline");
        let multiline_tab =
            SteeringGuidance::try_new("a\tb\n\"\\c\"".to_owned()).expect("multiline tab");

        let agy_pair = rendered_agy_prompt(&[entry_a.clone(), entry_nul.clone()]);
        let agy_forged = rendered_agy_prompt(core::slice::from_ref(&multiline_forged));
        let agy_tab = rendered_agy_prompt(core::slice::from_ref(&multiline_tab));
        assert_ne!(agy_pair, agy_forged);
        assert!(
            agy_pair.ends_with("\n\n## Operator Steering Guidance\n- a\n* (quoted) \"\\0\"\n"),
            "{agy_pair}"
        );
        assert!(
            agy_forged.ends_with(
                "\n\n## Operator Steering Guidance\n* (quoted) \"a\\n* (quoted) \\\"\\\\0\\\"\"\n"
            ),
            "{agy_forged}"
        );
        assert!(
            agy_tab.ends_with(
                "\n\n## Operator Steering Guidance\n* (quoted) \"a\\tb\\n\\\"\\\\c\\\"\"\n"
            ),
            "{agy_tab}"
        );

        let codex_pair = rendered_codex_prompt(&[entry_a, entry_nul]);
        let codex_forged = rendered_codex_prompt(core::slice::from_ref(&multiline_forged));
        let codex_tab = rendered_codex_prompt(core::slice::from_ref(&multiline_tab));
        assert_ne!(codex_pair, codex_forged);
        assert!(
            codex_pair.ends_with("\n\n## Operator Steering Guidance\n- a\n* (quoted) \"\\0\"\n"),
            "{codex_pair}"
        );
        assert!(
            codex_forged.ends_with(
                "\n\n## Operator Steering Guidance\n* (quoted) \"a\\n* (quoted) \\\"\\\\0\\\"\"\n"
            ),
            "{codex_forged}"
        );
        assert!(
            codex_tab.ends_with(
                "\n\n## Operator Steering Guidance\n* (quoted) \"a\\tb\\n\\\"\\\\c\\\"\"\n"
            ),
            "{codex_tab}"
        );
    }
}

mod agy_argv_prompt_budget {
    use symbiote_adapter_cli::{
        CliFailureClass, CliProviderConfig, CliWorkerPort, CommandSpec, ConcurrentCliWorkerPort,
        ExitCode, FakeProcessRunner, MAX_AGY_PRINT_PROMPT_BYTES, MAX_COMMAND_ARG_BYTES,
        MAX_PROMPT_BYTES, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, ProducerProvenance, WorkerPort, WorkerReport};

    struct CompletedHandle {
        stdout: String,
    }

    impl SpawnedProcess for CompletedHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(Some(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<0>()),
                self.stdout.clone(),
                String::new(),
            )))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct RecordingSpawner {
        stdout: String,
        recorded: Vec<CommandSpec>,
    }

    impl RecordingSpawner {
        fn new(stdout: &str) -> Self {
            Self { stdout: stdout.to_owned(), recorded: Vec::new() }
        }
    }

    impl ProcessSpawner for RecordingSpawner {
        type Handle = CompletedHandle;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.recorded.push(spec.clone());
            Ok(CompletedHandle { stdout: self.stdout.clone() })
        }
    }

    fn job_with_context(item: String) -> DispatchedJob<String> {
        DispatchedJob {
            job_id: JobId::const_new::<1>(),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(
                CapabilityId::const_new::<1>(),
                Context::try_new(vec![item]).expect("context"),
            ),
            deadline_epoch_ms: None,
        }
    }

    fn base_prompt_overhead(config: &CliProviderConfig) -> usize {
        let worker = CliWorkerPort::new(config.clone(), FakeProcessRunner::new(), Vec::new());
        match worker.producer_provenance(&job_with_context(String::new())) {
            ProducerProvenance::Recorded(rec) => rec.prompt().len(),
            ProducerProvenance::Synthetic => 0,
        }
    }

    #[test]
    fn enforces_131063_and_131064_boundaries_on_agy_while_preserving_131072_on_codex() {
        let agy_cfg = CliProviderConfig::agy();
        let agy_overhead = base_prompt_overhead(&agy_cfg);
        assert!(agy_overhead > 0);
        let agy_exact_job = job_with_context("x".repeat(MAX_AGY_PRINT_PROMPT_BYTES - agy_overhead));
        let agy_over_job =
            job_with_context("x".repeat(MAX_AGY_PRINT_PROMPT_BYTES - agy_overhead + 1));

        // 131_063-byte agy prompt dispatches cleanly on sync port including routed working dir.
        let mut agy_runner = FakeProcessRunner::new();
        agy_runner.push_stdout(
            r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
        );
        let wd = symbiote_adapter_cli::WorkingDir::try_new("/tmp".to_owned()).expect("wd");
        let mut router = symbiote_adapter_cli::CapabilityTaskRouter::new();
        let route = symbiote_adapter_cli::TaskRoute::Cli(symbiote_adapter_cli::CliTaskRoute::new(
            None,
            Some(wd),
        ));
        assert_eq!(
            router.insert(symbiote_adapter_cli::TaskRouteKey::for_job(&agy_exact_job), route),
            Ok(None)
        );
        let mut agy_sync =
            CliWorkerPort::new(agy_cfg.clone(), agy_runner, Vec::new()).with_task_router(router);
        assert!(matches!(
            agy_sync.producer_provenance(&agy_exact_job),
            ProducerProvenance::Recorded(rec) if rec.prompt().len() == MAX_AGY_PRINT_PROMPT_BYTES
        ));
        assert_eq!(agy_sync.dispatch(agy_exact_job.clone()), Ok(()));
        assert_eq!(
            agy_sync.poll_report(),
            Some(WorkerReport::Started { job: agy_exact_job.job_id })
        );
        assert!(matches!(agy_sync.poll_report(), Some(WorkerReport::Succeeded { .. })));
        assert_eq!(agy_sync.runner().recorded().len(), 1);

        // 131_064-byte agy prompt is refused fail-closed BEFORE dispatch on sync port.
        let mut agy_over_sync =
            CliWorkerPort::new(agy_cfg.clone(), FakeProcessRunner::new(), Vec::new());
        assert_eq!(agy_over_sync.producer_provenance(&agy_over_job), ProducerProvenance::Synthetic);
        assert_eq!(agy_over_sync.dispatch(agy_over_job.clone()), Ok(()));
        assert_eq!(
            agy_over_sync.poll_report(),
            Some(WorkerReport::Started { job: agy_over_job.job_id })
        );
        assert_eq!(
            agy_over_sync.poll_report(),
            Some(WorkerReport::Failed {
                job: agy_over_job.job_id,
                reason: FailureKind::ValidationRejected,
            })
        );
        assert_eq!(agy_over_sync.runner().recorded(), []);
        let diag = agy_over_sync.failure_diagnostic(agy_over_job.job_id).expect("diagnostic");
        assert_eq!(diag.class(), CliFailureClass::PromptTooLarge);
        assert!(diag.summary().contains("131064"));

        // 131_072-byte prompt remains accepted on stdin for codex.
        let codex_cfg = CliProviderConfig::codex();
        let codex_overhead = base_prompt_overhead(&codex_cfg);
        assert!(codex_overhead > 0);
        let codex_max_job = job_with_context("x".repeat(MAX_PROMPT_BYTES - codex_overhead));
        let mut codex_runner = FakeProcessRunner::new();
        codex_runner.push_stdout(
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[]}"}}"#,
        );
        let mut codex_sync = CliWorkerPort::new(codex_cfg, codex_runner, Vec::new());
        assert_eq!(codex_sync.dispatch(codex_max_job.clone()), Ok(()));
        assert_eq!(
            codex_sync.poll_report(),
            Some(WorkerReport::Started { job: codex_max_job.job_id })
        );
        assert!(matches!(codex_sync.poll_report(), Some(WorkerReport::Succeeded { .. })));
        assert_eq!(codex_sync.runner().recorded()[0].stdin.as_str().len(), MAX_PROMPT_BYTES);
    }

    #[test]
    fn concurrent_port_spawns_once_at_131063_and_zero_times_at_131064() {
        let agy_cfg = CliProviderConfig::agy();
        let agy_overhead = base_prompt_overhead(&agy_cfg);
        assert!(agy_overhead > 0);
        let agy_exact_job = job_with_context("x".repeat(MAX_AGY_PRINT_PROMPT_BYTES - agy_overhead));
        let agy_over_job =
            job_with_context("x".repeat(MAX_AGY_PRINT_PROMPT_BYTES - agy_overhead + 1));

        let ok_stdout =
            r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#;
        let mut agy_exact_conc = ConcurrentCliWorkerPort::new(
            agy_cfg.clone(),
            RecordingSpawner::new(ok_stdout),
            Vec::new(),
        );
        assert_eq!(agy_exact_conc.dispatch(agy_exact_job.clone()), Ok(()));
        assert_eq!(
            agy_exact_conc.poll_report(),
            Some(WorkerReport::Started { job: agy_exact_job.job_id })
        );
        assert!(matches!(agy_exact_conc.poll_report(), Some(WorkerReport::Succeeded { .. })));
        assert_eq!(agy_exact_conc.spawner().recorded.len(), 1);
        assert_eq!(
            agy_exact_conc.spawner().recorded[0]
                .args
                .iter()
                .find(|arg| arg.as_str().starts_with("--print="))
                .map(|arg| arg.as_str().len()),
            Some(MAX_COMMAND_ARG_BYTES)
        );

        let mut agy_over_conc =
            ConcurrentCliWorkerPort::new(agy_cfg, RecordingSpawner::new(ok_stdout), Vec::new());
        assert_eq!(agy_over_conc.dispatch(agy_over_job.clone()), Ok(()));
        assert_eq!(
            agy_over_conc.poll_report(),
            Some(WorkerReport::Failed {
                job: agy_over_job.job_id,
                reason: FailureKind::ValidationRejected,
            })
        );
        assert_eq!(agy_over_conc.spawner().recorded.len(), 0);
        let conc_diag = agy_over_conc.failure_diagnostic(agy_over_job.job_id).expect("diagnostic");
        assert_eq!(conc_diag.class(), CliFailureClass::PromptTooLarge);
        assert!(conc_diag.summary().contains("131064"));
    }
}
