mod append_steering_guidance {
    use proptest::prelude::*;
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

    fn rendered_agy_prompt(guidance: &[SteeringGuidance]) -> Option<String> {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
        );
        let mut worker = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
        worker.dispatch_with_guidance(sample_job(), guidance).ok()?;
        drop(worker.poll_report()?);
        drop(worker.poll_report()?);
        let spec = worker.runner().recorded().first()?;
        spec.args.as_slice().iter().find_map(|arg| arg.strip_prefix("--print=")).map(str::to_owned)
    }

    fn rendered_codex_prompt(guidance: &[SteeringGuidance]) -> Option<String> {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[]}"}}"#,
        );
        let mut worker = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new());
        worker.dispatch_with_guidance(sample_job(), guidance).ok()?;
        drop(worker.poll_report()?);
        drop(worker.poll_report()?);
        worker.runner().recorded().first().map(|spec| spec.stdin.as_str().to_owned())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn renders_empty_plain_and_control_steering_distinctly_without_raw_nul(
            prefix in "[a-zA-Z0-9]{1,8}",
            suffix in "[a-zA-Z0-9]{1,8}",
            ctrl_idx in 0usize..4,
        ) {
            let ctrl = ['\0', '\x07', '\x1b', '\u{2028}'][ctrl_idx];
            let Some(empty_prompt) = rendered_agy_prompt(&[]) else {
                return Err(TestCaseError::fail("empty prompt"));
            };
            prop_assert!(!empty_prompt.contains("## Operator Steering Guidance"));

            let raw_plain = format!("{prefix}\\0{suffix}");
            let raw_ctrl = format!("{prefix}{ctrl}{suffix}");
            let Some(quoted_ctrl) =
                symbiote_provider_contract::PromptText::quote_control_text(&raw_ctrl)
            else {
                return Err(TestCaseError::fail("control text must quote"));
            };
            let plain_lookalike = format!("(quoted) {quoted_ctrl}");
            let (Ok(g_plain), Ok(g_ctrl), Ok(g_lookalike)) = (
                SteeringGuidance::try_new(raw_plain.clone()),
                SteeringGuidance::try_new(raw_ctrl),
                SteeringGuidance::try_new(plain_lookalike.clone()),
            ) else {
                return Err(TestCaseError::fail("steering guidance"));
            };

            let Some(steered) = rendered_agy_prompt(&[g_plain, g_ctrl.clone()]) else {
                return Err(TestCaseError::fail("steered prompt"));
            };
            let plain_line = format!("\n\n## Operator Steering Guidance\n- {raw_plain}\n* (quoted) \"");
            prop_assert!(steered.contains(&plain_line));
            prop_assert!(!steered.contains('\0'));
            prop_assert!(steered.ends_with("\"\n"));

            let expected_ctrl_tail = format!("\n* (quoted) {quoted_ctrl}\n");
            let expected_plain_tail = format!("\n- {plain_lookalike}\n");

            let (Some(agy_ctrl), Some(agy_lookalike)) = (
                rendered_agy_prompt(core::slice::from_ref(&g_ctrl)),
                rendered_agy_prompt(core::slice::from_ref(&g_lookalike)),
            ) else {
                return Err(TestCaseError::fail("agy collision comparison"));
            };
            prop_assert_ne!(&agy_ctrl, &agy_lookalike);
            prop_assert!(agy_ctrl.ends_with(&expected_ctrl_tail));
            prop_assert!(agy_lookalike.ends_with(&expected_plain_tail));

            let (Some(codex_ctrl), Some(codex_lookalike)) = (
                rendered_codex_prompt(core::slice::from_ref(&g_ctrl)),
                rendered_codex_prompt(core::slice::from_ref(&g_lookalike)),
            ) else {
                return Err(TestCaseError::fail("codex collision comparison"));
            };
            prop_assert_ne!(&codex_ctrl, &codex_lookalike);
            prop_assert!(codex_ctrl.ends_with(&expected_ctrl_tail));
            prop_assert!(codex_lookalike.ends_with(&expected_plain_tail));

            // Multiline plain guidance must quote \n, \t, ", and \ so a single entry
            // never collides with a two-entry list for either agy or codex.
            let forged_raw = format!("{prefix}\n* (quoted) {quoted_ctrl}");
            let tab_raw = format!("{prefix}\t\"\\{suffix}\"\n{prefix}");
            let (Ok(g_prefix), Ok(g_forged), Ok(g_tab)) = (
                SteeringGuidance::try_new(prefix.clone()),
                SteeringGuidance::try_new(forged_raw),
                SteeringGuidance::try_new(tab_raw),
            ) else {
                return Err(TestCaseError::fail("multiline steering guidance"));
            };
            let expected_tab_tail =
                format!("\n* (quoted) \"{prefix}\\t\\\"\\\\{suffix}\\\"\\n{prefix}\"\n");
            let (Some(agy_pair), Some(agy_forged), Some(agy_tab)) = (
                rendered_agy_prompt(&[g_prefix.clone(), g_ctrl.clone()]),
                rendered_agy_prompt(core::slice::from_ref(&g_forged)),
                rendered_agy_prompt(core::slice::from_ref(&g_tab)),
            ) else {
                return Err(TestCaseError::fail("agy multiline comparison"));
            };
            prop_assert_ne!(&agy_pair, &agy_forged);
            prop_assert!(agy_tab.ends_with(&expected_tab_tail));

            let (Some(codex_pair), Some(codex_forged), Some(codex_tab)) = (
                rendered_codex_prompt(&[g_prefix, g_ctrl]),
                rendered_codex_prompt(core::slice::from_ref(&g_forged)),
                rendered_codex_prompt(core::slice::from_ref(&g_tab)),
            ) else {
                return Err(TestCaseError::fail("codex multiline comparison"));
            };
            prop_assert_ne!(&codex_pair, &codex_forged);
            prop_assert!(codex_tab.ends_with(&expected_tab_tail));
        }
    }
}
