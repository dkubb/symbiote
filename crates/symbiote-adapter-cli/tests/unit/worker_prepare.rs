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
