use proptest::prelude::*;
use symbiote_provider_contract::{ModelName, PromptText, provider_response_json_schema};

use super::{
    BuiltInOption, CliArg, CliCommandSpecError, CliExecutionMode, CliProviderConfig,
    CliProviderKind, ExtraCliArgs, MAX_EXTRA_CLI_ARGS, OutputSchemaPath, build_agy_args,
    build_command_spec, build_command_spec_with_output_schema, extract_cli_assistant_text,
};
use crate::runner::{CommandArg, MAX_AGY_PRINT_PROMPT_BYTES, MAX_COMMAND_ARG_BYTES};

mod built_in_option {
    use super::*;

    mod wire_str {
        use super::*;

        proptest! {
            #[test]
            fn matches_as_str_and_yields_nul_free_command_arg_for_every_member(
                idx in 0usize..BuiltInOption::members().len(),
            ) {
                let option = BuiltInOption::members()[idx];
                prop_assert_eq!(option.wire_str(), option.as_str());
                prop_assert!(!option.wire_str().contains('\0'));
                let arg = CommandArg::from(option);
                prop_assert_eq!(arg.as_str(), option.as_str());
            }
        }
    }
}

mod extra_cli_args {
    use super::*;

    mod empty {
        use super::*;

        proptest! {
            #[test]
            fn always_returns_empty_slice(_seed in 0u8..4) {
                let empty = ExtraCliArgs::empty();
                prop_assert!(empty.is_empty());
                prop_assert!(empty.as_slice().is_empty());
                prop_assert_eq!(ExtraCliArgs::default(), empty);
            }
        }
    }

    mod as_slice {
        use super::*;

        proptest! {
            #[test]
            fn preserves_exact_extra_arg_sequence(count in 0usize..=16) {
                let mut args = Vec::with_capacity(count);
                for idx in 0..count {
                    let arg = CliArg::try_new(format!("--extra-{idx}"))
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    args.push(arg);
                }
                let built = ExtraCliArgs::try_new(args.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(built.as_slice(), args.as_slice());
            }
        }
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn rejects_embedded_nul_bytes_in_cli_arg_at_any_position(
                prefix in "[ -~]{0,16}",
                suffix in "[ -~]{0,16}",
            ) {
                let with_nul = format!("{prefix}\0{suffix}");
                prop_assert!(CliArg::try_new(with_nul).is_err());
            }

            #[test]
            fn rejects_reserved_flags_and_overflow_while_accepting_bounded_args(
                count in 0usize..=8,
                reserved_idx in 0usize..6,
            ) {
                const RESERVED: [&str; 6] = [
                    "--json-schema",
                    "--json-schema={}",
                    "--json-schema=",
                    "--output-schema",
                    "--output-schema=/tmp/schema.json",
                    "--output-schema=",
                ];
                let mut args = Vec::with_capacity(count);
                for idx in 0..count {
                    let arg = CliArg::try_new(format!("--flag-{idx}"));
                    prop_assert!(arg.is_ok());
                    if let Ok(parsed) = arg {
                        args.push(parsed);
                    }
                }
                let built = ExtraCliArgs::try_new(args.clone());
                prop_assert_eq!(built.as_ref().map(ExtraCliArgs::as_slice), Ok(args.as_slice()));

                let bad_arg = CliArg::try_new(RESERVED[reserved_idx].to_owned());
                prop_assert!(bad_arg.is_ok());
                if let Ok(bad) = bad_arg {
                    let res = ExtraCliArgs::try_new(vec![bad]);
                    prop_assert!(res.as_ref().is_err_and(|e| e.to_string().contains("reserved")));
                }

                let fill = CliArg::try_new("--ok".to_owned());
                prop_assert!(fill.is_ok());
                if let Ok(fill_arg) = fill {
                    let over = ExtraCliArgs::try_new(vec![fill_arg; MAX_EXTRA_CLI_ARGS + 1]);
                    prop_assert!(over.is_err());
                }
            }
        }
    }
}

mod cli_execution_mode {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_every_member_through_parse_and_json(idx in 0usize..2) {
            let mode = CliExecutionMode::members()[idx];
            prop_assert_eq!(CliExecutionMode::parse(mode.as_str()), Ok(mode));
            let encoded = serde_json::to_string(&mode).ok();
            prop_assert_eq!(
                encoded.as_deref().and_then(|s| serde_json::from_str::<CliExecutionMode>(s).ok()),
                Some(mode)
            );
        }
    }
}

mod build_command_spec {
    use super::*;

    proptest! {
        #[test]
        fn delivers_any_prompt_safely_for_both_providers(
            prompt_raw in "[-a-zA-Z0-9_{}\":, \\n]{1,64}",
            model_raw in prop::option::of("[a-z0-9.-]{1,24}"),
            mode_idx in 0usize..2,
        ) {
            if let Ok(prompt) = PromptText::try_new(prompt_raw.clone()) {
                let mode = CliExecutionMode::members()[mode_idx];
                let expected_agy_mode = match mode {
                    CliExecutionMode::ReadOnly => "plan",
                    CliExecutionMode::WorkspaceWrite => "auto",
                };
                let expected_codex_sandbox = match mode {
                    CliExecutionMode::ReadOnly => "read-only",
                    CliExecutionMode::WorkspaceWrite => "workspace-write",
                };
                let model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                let mut agy_cfg = CliProviderConfig::agy().with_execution_mode(mode);
                agy_cfg.model.clone_from(&model);
                let expected_schema = provider_response_json_schema().to_string();
                let agy_spec = build_command_spec(&agy_cfg, &prompt)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(agy_spec.program.as_str(), "agy");
                prop_assert_eq!(agy_spec.stdin.as_str(), "");
                prop_assert_eq!(
                    &agy_spec.args.as_slice()[..7],
                    &[
                        "--sandbox",
                        "--output-format",
                        "json",
                        "--mode",
                        expected_agy_mode,
                        "--json-schema",
                        expected_schema.as_str(),
                    ]
                );
                let expected_flag = format!("--print={prompt_raw}");
                prop_assert_eq!(
                    agy_spec.args.last().map(crate::runner::CommandArg::as_str),
                    Some(expected_flag.as_str())
                );
                let encoded = serde_json::to_string(&agy_spec.args).ok();
                let decoded = encoded.as_deref().and_then(|s| {
                    serde_json::from_str::<crate::runner::CommandArgs>(s).ok()
                });
                prop_assert_eq!(decoded, Some(agy_spec.args));

                let mut codex_cfg = CliProviderConfig::codex().with_execution_mode(mode);
                codex_cfg.model = model;
                let codex_spec = build_command_spec(&codex_cfg, &prompt)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(codex_spec.program.as_str(), "codex");
                prop_assert_eq!(codex_spec.stdin.as_str(), prompt_raw.as_str());
                prop_assert!(!codex_spec.args.iter().any(|arg| arg == "--json-schema"));
                prop_assert_eq!(
                    &codex_spec.args.as_slice()[..7],
                    &[
                        "exec",
                        "--json",
                        "--ephemeral",
                        "--sandbox",
                        expected_codex_sandbox,
                        "--color",
                        "never",
                    ]
                );
                prop_assert_eq!(codex_spec.args.last().map(crate::runner::CommandArg::as_str), Some("-"));
                let encoded = serde_json::to_string(&codex_spec.args).ok();
                let decoded = encoded.as_deref().and_then(|s| {
                    serde_json::from_str::<crate::runner::CommandArgs>(s).ok()
                });
                prop_assert_eq!(decoded, Some(codex_spec.args));

                let nul_err = PromptText::try_new(format!("sekrit-{prompt_raw}\0end"));
                prop_assert!(nul_err.is_err());
                if let Err(err) = nul_err {
                    let msg = err.to_string();
                    prop_assert!(msg.contains("NUL byte"), "{msg}");
                    prop_assert!(!msg.contains("sekrit"), "{msg}");
                }
            }
        }
        #[test]
        fn enforces_exact_agy_argv_boundary_while_preserving_codex_stdin(
            len_offset in 0usize..=9,
            mode_idx in 0usize..2,
        ) {
            let prompt_len = MAX_AGY_PRINT_PROMPT_BYTES + len_offset;
            let prompt = PromptText::try_new("a".repeat(prompt_len))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let mode = CliExecutionMode::members()[mode_idx];
            let agy_cfg = CliProviderConfig::agy().with_execution_mode(mode);
            let codex_cfg = CliProviderConfig::codex().with_execution_mode(mode);

            let agy_res = build_command_spec(&agy_cfg, &prompt);
            if prompt_len <= MAX_AGY_PRINT_PROMPT_BYTES {
                let spec = agy_res.map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(spec.args.last().map(|a| a.as_str().len()), Some(MAX_COMMAND_ARG_BYTES));
            } else {
                prop_assert_eq!(
                    agy_res,
                    Err(CliCommandSpecError::ArgvPromptTooLarge {
                        provider: CliProviderKind::Agy,
                        actual: prompt_len,
                        max: MAX_AGY_PRINT_PROMPT_BYTES,
                    })
                );
            }

            let codex_spec = build_command_spec(&codex_cfg, &prompt)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert_eq!(codex_spec.stdin.as_str().len(), prompt_len);

            // Pinned multibyte UTF-8 boundary with identical char count (65_532 chars):
            // 65_531 * 'é' + 'a' (131_063 bytes) accepted vs 65_532 * 'é' (131_064 bytes) rejected.
            let mut utf8_fit_raw = "é".repeat(65_531);
            utf8_fit_raw.push('a');
            prop_assert_eq!(utf8_fit_raw.chars().count(), 65_532);
            prop_assert_eq!(utf8_fit_raw.len(), MAX_AGY_PRINT_PROMPT_BYTES);
            let utf8_fit = PromptText::try_new(utf8_fit_raw)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let utf8_spec = build_command_spec(&agy_cfg, &utf8_fit)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert_eq!(
                utf8_spec.args.last().map(|a| a.as_str().len()),
                Some(MAX_COMMAND_ARG_BYTES)
            );
            let utf8_over_raw = "é".repeat(65_532);
            prop_assert_eq!(utf8_over_raw.chars().count(), 65_532);
            prop_assert_eq!(utf8_over_raw.len(), MAX_AGY_PRINT_PROMPT_BYTES + 1);
            let utf8_over = PromptText::try_new(utf8_over_raw)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert_eq!(
                build_command_spec(&agy_cfg, &utf8_over),
                Err(CliCommandSpecError::ArgvPromptTooLarge {
                    provider: CliProviderKind::Agy,
                    actual: MAX_AGY_PRINT_PROMPT_BYTES + 1,
                    max: MAX_AGY_PRINT_PROMPT_BYTES,
                })
            );

            let huge_schema =
                serde_json::Value::String("s".repeat(MAX_COMMAND_ARG_BYTES + 1 + len_offset));
            let small = PromptText::try_new("ok".to_owned())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert_eq!(
                build_agy_args(&agy_cfg, &small, &huge_schema),
                Err(CliCommandSpecError::JsonSchemaArgTooLarge {
                    provider: CliProviderKind::Agy,
                    actual: huge_schema.to_string().len(),
                })
            );
        }
    }
}

mod build_command_spec_with_output_schema {
    use super::*;

    proptest! {
        #[test]
        fn builds_complete_argv_stdin_and_working_dir_for_both_providers(
            prompt_raw in "[-a-zA-Z0-9_{}\":, \\n]{1,48}",
            model_raw in prop::option::of("[a-z0-9.-]{1,16}"),
            custom_prog_tag in prop::option::of("[a-z0-9_-]{1,12}"),
            mode_idx in 0usize..2,
            include_schema in any::<bool>(),
            include_dir in any::<bool>(),
            extra_count in prop_oneof![Just(0usize), 1usize..=4usize, Just(64usize)],
        ) {
            prop_assert_eq!(MAX_EXTRA_CLI_ARGS, 64);
            let prompt = PromptText::try_new(prompt_raw.clone())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let mode = CliExecutionMode::members()[mode_idx];
            let expected_agy_mode = match mode {
                CliExecutionMode::ReadOnly => "plan",
                CliExecutionMode::WorkspaceWrite => "auto",
            };
            let expected_codex_sandbox = match mode {
                CliExecutionMode::ReadOnly => "read-only",
                CliExecutionMode::WorkspaceWrite => "workspace-write",
            };
            let model = match model_raw {
                Some(raw_model) => Some(
                    ModelName::try_new(raw_model)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?,
                ),
                None => None,
            };
            let working_dir = if include_dir {
                Some(
                    crate::runner::WorkingDir::try_new("/tmp/prop-work".to_owned())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?,
                )
            } else {
                None
            };
            let mut extra_items = Vec::with_capacity(extra_count);
            for idx in 0..extra_count {
                let arg = CliArg::try_new(format!("--extra-{idx}"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                extra_items.push(arg);
            }
            let extra = ExtraCliArgs::try_new(extra_items)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let schema_path = if include_schema {
                Some(
                    OutputSchemaPath::try_new("/tmp/prop-schema.json".to_owned())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?,
                )
            } else {
                None
            };
            let expected_schema = provider_response_json_schema().to_string();

            let mut agy_cfg = CliProviderConfig::agy().with_execution_mode(mode);
            let expected_agy_prog = if let Some(tag) = custom_prog_tag.as_ref() {
                let custom = crate::runner::ProgramName::try_new(format!("/opt/agy-{tag}"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                agy_cfg.program = custom.clone();
                custom
            } else {
                crate::runner::ProgramName::AGY
            };
            agy_cfg.model.clone_from(&model);
            agy_cfg.working_dir.clone_from(&working_dir);
            agy_cfg.extra_args = extra.clone();
            let agy_spec =
                build_command_spec_with_output_schema(&agy_cfg, &prompt, schema_path.as_ref())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let mut expected_agy = vec![
                "--sandbox".to_owned(),
                "--output-format".to_owned(),
                "json".to_owned(),
                "--mode".to_owned(),
                expected_agy_mode.to_owned(),
                "--json-schema".to_owned(),
                expected_schema,
            ];
            if let Some(m) = model.as_ref() {
                expected_agy.push("--model".to_owned());
                expected_agy.push(m.as_str().to_owned());
            }
            expected_agy.push(format!("--print={prompt_raw}"));
            expected_agy.extend(extra.iter().map(|a| a.as_str().to_owned()));
            prop_assert_eq!(agy_spec.program, expected_agy_prog);
            prop_assert_eq!(agy_spec.args.as_slice(), expected_agy.as_slice());
            prop_assert_eq!(agy_spec.stdin.as_str(), "");
            prop_assert_eq!(&agy_spec.working_dir, &working_dir);

            let mut codex_cfg = CliProviderConfig::codex().with_execution_mode(mode);
            let expected_codex_prog = if let Some(tag) = custom_prog_tag.as_ref() {
                let custom = crate::runner::ProgramName::try_new(format!("/opt/codex-{tag}"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                codex_cfg.program = custom.clone();
                custom
            } else {
                crate::runner::ProgramName::CODEX
            };
            codex_cfg.model = model.clone();
            codex_cfg.working_dir.clone_from(&working_dir);
            codex_cfg.extra_args = extra.clone();
            let codex_spec =
                build_command_spec_with_output_schema(&codex_cfg, &prompt, schema_path.as_ref())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let mut expected_codex = vec![
                "exec".to_owned(),
                "--json".to_owned(),
                "--ephemeral".to_owned(),
                "--sandbox".to_owned(),
                expected_codex_sandbox.to_owned(),
                "--color".to_owned(),
                "never".to_owned(),
            ];
            if let Some(path) = schema_path.as_ref() {
                expected_codex.push("--output-schema".to_owned());
                expected_codex.push(path.as_str().to_owned());
            }
            if let Some(m) = model.as_ref() {
                expected_codex.push("--model".to_owned());
                expected_codex.push(m.as_str().to_owned());
            }
            expected_codex.push("-".to_owned());
            expected_codex.extend(extra.iter().map(|a| a.as_str().to_owned()));
            prop_assert_eq!(codex_spec.program, expected_codex_prog);
            prop_assert_eq!(codex_spec.args.as_slice(), expected_codex.as_slice());
            prop_assert_eq!(codex_spec.stdin.as_str(), prompt_raw.as_str());
            prop_assert_eq!(&codex_spec.working_dir, &working_dir);
        }
    }
}

mod extract_cli_assistant_text {
    use super::*;

    proptest! {
        #[test]
        fn reports_pending_and_terminal_errors_even_after_an_answer(
            message in "[a-z]{1,64}",
            terminal in any::<bool>(),
        ) {
            let answer = r#"{"type":"agent_message","text":"old"}"#;
            let failure = if terminal {
                format!(r#"{{"type":"turn.failed","error":{{"message":"{message}"}}}}"#)
            } else {
                format!(r#"{{"type":"error","message":"{message}"}}"#)
            };
            let log = format!("{answer}\n{failure}");

            let result = extract_cli_assistant_text(CliProviderKind::Codex, &log);

            prop_assert_eq!(result, Err(crate::CliGatewayError::ProviderReportedError(message)));
        }

        #[test]
        fn extracts_non_empty_assistant_payload_from_agy_and_codex_envelopes(
            body in "[a-zA-Z0-9_{}\":, -]{1,48}"
        ) {
            prop_assume!(!body.trim().is_empty());

            let agy_receipt = serde_json::json!({
                "status": "SUCCESS",
                "conversation_id": "conv-prop",
                "response": body,
            });
            let agy_out = extract_cli_assistant_text(
                CliProviderKind::Agy,
                &agy_receipt.to_string(),
            );
            prop_assert_eq!(agy_out, Ok(body.clone()));

            let codex_event = serde_json::json!({
                "type": "item.completed",
                "item": {
                    "id": "msg-1",
                    "type": "agent_message",
                    "text": body,
                }
            });
            let codex_stream = format!(
                "{{\"type\":\"thread.started\"}}\n{codex_event}\n{{\"type\":\"turn.completed\"}}"
            );
            let codex_out = extract_cli_assistant_text(CliProviderKind::Codex, &codex_stream);
            prop_assert_eq!(codex_out, Ok(body));
        }

        #[test]
        fn refuses_blank_output_of_both_providers(blank in "[ \t\r\n]{0,16}") {
            for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
                prop_assert_eq!(
                    extract_cli_assistant_text(provider, &blank),
                    Err(crate::provider::CliGatewayError::EmptyOutput)
                );
            }
        }
    }
}

mod cli_provider_kind {
    use super::*;
    use crate::env_policy::ChildEnvPolicy;

    mod default_env_policy {
        use super::*;

        proptest! {
            #[test]
            fn returns_zero_secret_operational_policy_for_every_provider(idx in 0usize..2) {
                let kind = CliProviderKind::members()[idx];
                let expected = match kind {
                    CliProviderKind::Agy => ChildEnvPolicy::network_proxy_and_ca(),
                    CliProviderKind::Codex => ChildEnvPolicy::codex_operational(),
                };
                let policy = kind.default_env_policy();
                prop_assert_eq!(policy.clone(), expected);
                prop_assert!(!policy.allows_any_secret());
            }
        }
    }

    mod max_prompt_bytes {
        use super::*;

        proptest! {
            #[test]
            fn returns_provider_specific_prompt_ceiling(idx in 0usize..2) {
                let kind = CliProviderKind::members()[idx];
                let expected = match kind {
                    CliProviderKind::Agy => MAX_AGY_PRINT_PROMPT_BYTES,
                    CliProviderKind::Codex => symbiote_provider_contract::MAX_PROMPT_BYTES,
                };
                prop_assert_eq!(kind.max_prompt_bytes(), expected);
            }
        }
    }

    mod schema_profile {
        use symbiote_provider_contract::ResponseSchemaProfile;

        use super::*;

        proptest! {
            #[test]
            fn maps_every_provider_member_to_exact_response_schema_profile(idx in 0usize..2) {
                let kind = CliProviderKind::members()[idx];
                let expected = match kind {
                    CliProviderKind::Agy => ResponseSchemaProfile::Standard,
                    CliProviderKind::Codex => ResponseSchemaProfile::OpenAiStrict,
                };
                prop_assert_eq!(kind.schema_profile(), expected);
                prop_assert_eq!(kind.schema_profile().json_schema(), expected.json_schema());
            }
        }
    }
}

mod cli_provider_config {
    use super::*;
    use crate::env_policy::{
        ChildEnvPolicy, ChildEnvPolicyError, EnvVarName, OperationalEnvProfile,
        OperationalEnvVarName, SecretEnvVarName,
    };
    use crate::runner::{CliTimeoutSecs, ProgramName};

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn constructs_zero_secret_defaults_for_every_provider(provider_idx in 0usize..2) {
                let kind = CliProviderKind::members()[provider_idx];
                let cfg = CliProviderConfig::new(kind);
                prop_assert_eq!(cfg.provider, kind);
                prop_assert_eq!(cfg.program, kind.default_program());
                prop_assert_eq!(cfg.execution_mode, CliExecutionMode::ReadOnly);
                prop_assert_eq!(cfg.timeout_secs, CliTimeoutSecs::DEFAULT);
                prop_assert_eq!(cfg.env_policy.clone(), kind.default_env_policy());
                prop_assert!(!cfg.env_policy.allows_any_secret());
            }
        }
    }

    mod agy {
        use super::*;

        proptest! {
            #[test]
            fn matches_new_agy_with_proxy_and_ca_without_codex_home(secret_idx in 0u8..8) {
                let cfg = CliProviderConfig::agy();
                prop_assert_eq!(cfg.clone(), CliProviderConfig::new(CliProviderKind::Agy));
                prop_assert_eq!(cfg.program, ProgramName::AGY);
                prop_assert_eq!(cfg.env_policy.clone(), ChildEnvPolicy::network_proxy_and_ca());
                prop_assert!(!cfg.env_policy.allows_any_secret());
                let codex_home = EnvVarName::try_new("CODEX_HOME");
                prop_assert_eq!(
                    codex_home.as_ref().map(|n| cfg.env_policy.allows_env_var(n)),
                    Ok(false)
                );
                let secret = EnvVarName::try_new(format!("PROVIDER_{secret_idx:02}_API_KEY"));
                prop_assert_eq!(
                    secret.as_ref().map(|n| cfg.env_policy.allows_env_var(n)),
                    Ok(false)
                );
            }
        }
    }

    mod codex {
        use super::*;

        proptest! {
            #[test]
            fn matches_new_codex_with_codex_home_and_zero_secrets(secret_idx in 0u8..8) {
                let cfg = CliProviderConfig::codex();
                prop_assert_eq!(cfg.clone(), CliProviderConfig::new(CliProviderKind::Codex));
                prop_assert_eq!(cfg.program, ProgramName::CODEX);
                prop_assert_eq!(cfg.env_policy.clone(), ChildEnvPolicy::codex_operational());
                prop_assert!(!cfg.env_policy.allows_any_secret());
                let codex_home = EnvVarName::try_new("CODEX_HOME");
                prop_assert_eq!(
                    codex_home.as_ref().map(|n| cfg.env_policy.allows_env_var(n)),
                    Ok(true)
                );
                let secret = EnvVarName::try_new(format!("PROVIDER_{secret_idx:02}_API_KEY"));
                prop_assert_eq!(
                    secret.as_ref().map(|n| cfg.env_policy.allows_env_var(n)),
                    Ok(false)
                );
            }
        }
    }

    mod with_execution_mode {
        use super::*;

        proptest! {
            #[test]
            fn updates_only_execution_mode(provider_idx in 0usize..2, mode_idx in 0usize..2) {
                let kind = CliProviderKind::members()[provider_idx];
                let mode = CliExecutionMode::members()[mode_idx];
                let base = CliProviderConfig::new(kind);
                let updated = base.clone().with_execution_mode(mode);
                prop_assert_eq!(updated.execution_mode, mode);
                prop_assert_eq!(updated.provider, base.provider);
                prop_assert_eq!(updated.program, base.program);
                prop_assert_eq!(updated.timeout_secs, base.timeout_secs);
                prop_assert_eq!(updated.env_policy, base.env_policy);
            }
        }
    }

    mod with_timeout_secs {
        use super::*;
        use core::num::NonZeroU16;

        proptest! {
            #[test]
            fn updates_only_timeout_secs(provider_idx in 0usize..2, secs in 1u16..=3_600) {
                let kind = CliProviderKind::members()[provider_idx];
                let timeout = NonZeroU16::new(secs).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                prop_assert!(timeout.is_some());
                if let Some(timeout) = timeout {
                    let base = CliProviderConfig::new(kind);
                    let updated = base.clone().with_timeout_secs(timeout);
                    prop_assert_eq!(updated.timeout_secs, timeout);
                    prop_assert_eq!(updated.provider, base.provider);
                    prop_assert_eq!(updated.execution_mode, base.execution_mode);
                    prop_assert_eq!(updated.env_policy, base.env_policy);
                }
            }
        }
    }

    mod with_env_policy {
        use super::*;

        proptest! {
            #[test]
            fn replaces_only_env_policy_for_any_profile_mask(
                provider_idx in 0usize..2,
                mask in 0u8..8,
            ) {
                let kind = CliProviderKind::members()[provider_idx];
                let mut policy = ChildEnvPolicy::minimal();
                for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                    if (mask & (1u8 << idx)) != 0 {
                        policy = policy.with_profile(profile);
                    }
                }
                let base = CliProviderConfig::new(kind);
                let updated = base.clone().with_env_policy(policy.clone());
                prop_assert_eq!(updated.env_policy, policy);
                prop_assert_eq!(updated.provider, base.provider);
                prop_assert_eq!(updated.program, base.program);
                prop_assert_eq!(updated.execution_mode, base.execution_mode);
                prop_assert_eq!(updated.timeout_secs, base.timeout_secs);
            }
        }
    }

    mod try_with_operational_env_var {
        use super::*;

        proptest! {
            #[test]
            fn appends_non_secret_var_and_propagates_overflow(
                provider_idx in 0usize..2,
                op_idx in 0u8..16,
            ) {
                let kind = CliProviderKind::members()[provider_idx];
                let op_name = format!("CUSTOM_OP_{op_idx:02}");
                let op = OperationalEnvVarName::try_new(op_name.clone());
                prop_assert!(op.is_ok());
                if let Ok(op) = op {
                    let updated = CliProviderConfig::new(kind).try_with_operational_env_var(op);
                    prop_assert!(updated.is_ok());
                    if let Ok(cfg) = updated {
                        prop_assert!(!cfg.env_policy.allows_any_secret());
                        let parsed = EnvVarName::try_new(op_name);
                        prop_assert_eq!(
                            parsed.as_ref().map(|n| cfg.env_policy.allows_env_var(n)),
                            Ok(true)
                        );
                    }
                }

                let filled = (0..crate::MAX_OPERATIONAL_ENV_VARS).try_fold(
                    CliProviderConfig::new(kind),
                    |cfg, idx| {
                        OperationalEnvVarName::try_new(format!("FULL_OP_{idx:02}"))
                            .ok()
                            .and_then(|var| cfg.try_with_operational_env_var(var).ok())
                    },
                );
                let extra = OperationalEnvVarName::try_new("ZZ_OVERFLOW_OP").ok();
                prop_assert_eq!(
                    filled.zip(extra).map(|(cfg, var)| cfg.try_with_operational_env_var(var)),
                    Some(Err(ChildEnvPolicyError::TooManyOperationalVars {
                        actual: crate::MAX_OPERATIONAL_ENV_VARS + 1
                    }))
                );
            }
        }
    }

    mod try_with_secret_env_var {
        use super::*;

        proptest! {
            #[test]
            fn scopes_opt_in_secret_and_propagates_overflow(
                provider_idx in 0usize..2,
                secret_idx in 0u8..8,
            ) {
                let kind = CliProviderKind::members()[provider_idx];
                let sibling_kind = CliProviderKind::members()[1 - provider_idx];
                let secret_key = format!("PROVIDER_{secret_idx:02}_API_KEY");
                let sec = SecretEnvVarName::try_new(secret_key.clone());
                prop_assert!(sec.is_ok());
                if let Ok(sec) = sec {
                    let updated = CliProviderConfig::new(kind).try_with_secret_env_var(sec);
                    prop_assert!(updated.is_ok());
                    if let Ok(cfg) = updated {
                        prop_assert!(cfg.env_policy.allows_any_secret());
                        let env_key = EnvVarName::try_new(secret_key.clone());
                        prop_assert_eq!(
                            env_key.as_ref().map(|n| cfg.env_policy.allows_env_var(n)),
                            Ok(true)
                        );
                        let sibling = CliProviderConfig::new(sibling_kind);
                        prop_assert!(!sibling.env_policy.allows_any_secret());
                        prop_assert_eq!(
                            env_key.as_ref().map(|n| sibling.env_policy.allows_env_var(n)),
                            Ok(false)
                        );
                    }
                }

                let filled = (0..crate::MAX_SECRET_ENV_VARS).try_fold(
                    CliProviderConfig::new(kind),
                    |cfg, idx| {
                        SecretEnvVarName::try_new(format!("FULL_SEC_{idx:02}_KEY"))
                            .ok()
                            .and_then(|var| cfg.try_with_secret_env_var(var).ok())
                    },
                );
                let extra = SecretEnvVarName::try_new("ZZ_OVERFLOW_KEY").ok();
                prop_assert_eq!(
                    filled.zip(extra).map(|(cfg, var)| cfg.try_with_secret_env_var(var)),
                    Some(Err(ChildEnvPolicyError::TooManySecretVars {
                        actual: crate::MAX_SECRET_ENV_VARS + 1
                    }))
                );
            }
        }
    }

    mod serde {
        use super::*;

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_explicit_opt_in_and_defaults_omitted_env_policy(
                    provider_idx in 0usize..2,
                    secret_idx in 0u8..8,
                ) {
                    let kind = CliProviderKind::members()[provider_idx];
                    let minimal_json = serde_json::json!({
                        "provider": kind.as_str(),
                        "program": kind.default_program().as_str(),
                    })
                    .to_string();
                    prop_assert_eq!(
                        serde_json::from_str::<CliProviderConfig>(&minimal_json).ok(),
                        Some(CliProviderConfig::new(kind))
                    );

                    let secret_key = format!("PROVIDER_{secret_idx:02}_API_KEY");
                    let sec = SecretEnvVarName::try_new(secret_key);
                    prop_assert!(sec.is_ok());
                    if let Ok(sec) = sec {
                        let built = CliProviderConfig::new(kind).try_with_secret_env_var(sec);
                        prop_assert!(built.is_ok());
                        if let Ok(cfg) = built {
                            let encoded = serde_json::to_string(&cfg);
                            prop_assert!(encoded.is_ok());
                            if let Ok(json) = encoded {
                                prop_assert_eq!(
                                    serde_json::from_str::<CliProviderConfig>(&json).ok(),
                                    Some(cfg)
                                );
                            }
                        }
                    }

                    let bad_json = serde_json::json!({
                        "provider": kind.as_str(),
                        "program": kind.default_program().as_str(),
                        "unknown_field": true,
                    })
                    .to_string();
                    let err = serde_json::from_str::<CliProviderConfig>(&bad_json);
                    prop_assert!(err.as_ref().is_err_and(|e| e.to_string().contains("unknown field")));
                }

                #[test]
                fn liveness_timeout_and_build_cache_round_trip(
                    liveness_raw in prop::option::of(1u16..=3_600u16),
                    use_sccache in any::<bool>(),
                ) {
                    let liveness = liveness_raw.and_then(|raw| {
                        core::num::NonZeroU16::new(raw)
                            .and_then(|nz| crate::runner::LivenessTimeoutSecs::try_new(nz).ok())
                    });
                    let cache = if use_sccache {
                        crate::env_policy::SharedBuildCacheMode::Sccache
                    } else {
                        crate::env_policy::SharedBuildCacheMode::Disabled
                    };
                    let cfg = CliProviderConfig::agy()
                        .with_liveness_timeout_secs(liveness)
                        .with_build_cache(cache.clone());
                    prop_assert_eq!(cfg.liveness_policy().liveness_timeout(), liveness);
                    prop_assert_eq!(cfg.build_cache(), &cache);
                    let encoded = serde_json::to_string(&cfg).ok();
                    prop_assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|j| serde_json::from_str::<CliProviderConfig>(j).ok()),
                        Some(cfg)
                    );
                }
            }
        }
    }
}

mod full_provider_contracts {
    use super::super::CliGatewayError;
    use super::*;
    use crate::env_policy::{ChildEnvPolicy, OperationalEnvVarName, SecretEnvVarName};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn extra_cli_args_config_builders_and_stdout_extractors_enforce_all_fail_closed_contracts(
            msg in "[a-zA-Z0-9][a-zA-Z0-9_-]{0,16}",
        ) {
            // 1. ExtraCliArgs: reserved built-ins, aliases, --config settings, short flags, switches, bare words, Deref, Serialize/Deserialize, JsonSchema!
            let reserved_cases: &[&[&str]] = &[
                &["--sandbox"],
                &["--mode=auto"],
                &["--model=gpt-5.4"],
                &["--print=hi"],
                &["--output-format=json"],
                &["--full-auto"],
                &["--cd", "/tmp"],
                &["--profile=x"],
                &["--prompt=hi"],
                &["--output-last-message=f"],
                &["--settings=f"],
                &["--dangerously-skip-permissions"],
                &["--config", "model=gpt"],
                &["--config", " \"model\" = gpt"],
                &["--config", "approval_policy=never"],
                &["--config", "sandbox_mode=off"],
                &["--config", "developer_instructions=hi"],
                &["--config=model=gpt"],
                &["-s"],
                &["-C", "/tmp"],
                &["-m", "gpt"],
                &["-o", "out.json"],
                &["-cmodel=gpt"],
                &["-c=approval_policy=never"],
                &["-"],
                &["--"],
                &["bare_prompt"],
                &["--skip-git-repo-check", "bare_prompt"],
                &["--config", "safe_key=1", "bare_prompt"],
            ];
            for case in reserved_cases {
                let args: Vec<CliArg> = case
                    .iter()
                    .filter_map(|s| CliArg::try_new((*s).to_owned()).ok())
                    .collect();
                prop_assert!(ExtraCliArgs::try_new(args).is_err());
            }

            let allowed_args: Vec<CliArg> = [
                "--skip-git-repo-check",
                "-x",
                "val1",
                "--config",
                "safe_key=1",
                "--custom=1",
            ]
            .into_iter()
            .filter_map(|s| CliArg::try_new(s.to_owned()).ok())
            .collect();
            let extra = ExtraCliArgs::try_new(allowed_args);
            prop_assert!(extra.is_ok());
            if let Ok(extra) = extra {
                let slice: &[CliArg] = &extra;
                prop_assert_eq!(slice.len(), 6);
                let json_str = serde_json::to_string(&extra).ok();
                prop_assert_eq!(
                    json_str.as_deref().and_then(|s| serde_json::from_str::<ExtraCliArgs>(s).ok()),
                    Some(extra)
                );
            }
            prop_assert!(serde_json::from_str::<ExtraCliArgs>(r#"["--sandbox"]"#).is_err());
            prop_assert!(serde_json::from_str::<ExtraCliArgs>("123").is_err());
            let schema = schemars::schema_for!(ExtraCliArgs);
            prop_assert!(schema.as_object().is_some());

            // 2. CliProviderConfig builders + Deserialize with default env_policy!
            let agy_cfg = CliProviderConfig::agy().with_env_policy(ChildEnvPolicy::minimal());
            let codex_cfg = CliProviderConfig::codex();
            prop_assert_eq!(agy_cfg.provider, CliProviderKind::Agy);
            prop_assert_eq!(codex_cfg.provider, CliProviderKind::Codex);
            if let (Ok(op_var), Ok(sec_var)) = (
                OperationalEnvVarName::try_new("MY_CUSTOM_OP".to_owned()),
                SecretEnvVarName::try_new("MY_CUSTOM_TOKEN".to_owned()),
            ) {
                let with_op = agy_cfg.try_with_operational_env_var(op_var);
                prop_assert!(with_op.is_ok());
                if let Ok(c) = with_op {
                    prop_assert!(c.try_with_secret_env_var(sec_var).is_ok());
                }
            }
            let min_cfg_json = r#"{"provider":"agy","program":"agy"}"#;
            let parsed_min = serde_json::from_str::<CliProviderConfig>(min_cfg_json);
            prop_assert!(parsed_min.is_ok());

            // 3. extract_cli_assistant_text for Agy (plain, direct JSON, receipt all branches, NDJSON all branches)!
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, "   "),
                Err(CliGatewayError::EmptyOutput)
            );
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, &msg),
                Ok(msg.clone())
            );
            let direct = format!(r#"{{"outcome":1,"context_delta":["{msg}"]}}"#);
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, &direct),
                Ok(direct)
            );
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"outcome":1,"context_delta":[],"extra":2}"#),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "direct object with extra key rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"structured_output":{"outcome":1}}"#),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "receipt with only structured_output missing status rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"unknown":1}"#),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "unknown agy object rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{bad"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "bad single-line agy json rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"response":"hi"}"#),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "missing status rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"status":123}"#),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "non-string status rejected");
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"status":"ERROR","error":"boom"}"#),
                Err(CliGatewayError::ProviderReportedError("boom".to_owned()))
            );
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"status":"FAILED"}"#),
                Err(CliGatewayError::ProviderReportedError("FAILED".to_owned()))
            );
            let with_struct = r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#;
            prop_assert!(extract_cli_assistant_text(CliProviderKind::Agy, with_struct).is_ok());
            let with_resp = format!(r#"{{"status":"SUCCESS","structured_output":null,"response":"{msg}"}}"#);
            prop_assert_eq!(extract_cli_assistant_text(CliProviderKind::Agy, &with_resp), Ok(msg.clone()));
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"status":"SUCCESS","response":"  "}"#),
                Err(CliGatewayError::MissingAssistantText)
            );
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"status":"SUCCESS","response":123}"#),
                Err(CliGatewayError::MissingAssistantText)
            );
            // Direct JSON object with "outcome" but missing "context_delta" is NOT a direct provider response object
            // and is rejected as an unrecognized JSON receipt object for Agy.
            let outcome_only = r#"{"outcome":1}"#;
            prop_assert!(
                matches!(
                    extract_cli_assistant_text(CliProviderKind::Agy, outcome_only),
                    Err(CliGatewayError::MalformedProviderOutput(_))
                ),
                "outcome without context_delta is not a direct provider response object"
            );

            // Agy NDJSON paths!
            let ndjson_ok = format!(
                "{{\"event\":\"delta\"}}\n{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"response\":\"{msg}\"}}}}"
            );
            prop_assert_eq!(extract_cli_assistant_text(CliProviderKind::Agy, &ndjson_ok), Ok(msg.clone()));
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, r#"{"event":"delta"}"#),
                Err(CliGatewayError::MissingAssistantText)
            );
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"result\",\"result\":123}"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "non-object result rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"delta\"}\n{bad"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "malformed ndjson line rejected");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"delta\"}\n123"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "non-object ndjson line rejected");

            // 4. extract_cli_assistant_text for Codex (plain, direct JSON, JSONL all event types & errors)!
            prop_assert_eq!(extract_cli_assistant_text(CliProviderKind::Codex, &msg), Ok(msg.clone()));
            let codex_direct = format!(r#"{{"outcome":1,"context_delta":["{msg}"]}}"#);
            prop_assert_eq!(extract_cli_assistant_text(CliProviderKind::Codex, &codex_direct), Ok(codex_direct));
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Codex, "{bad\n"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "bad codex jsonl");
            prop_assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Codex, "{\"type\":\"x\"}\n123"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ), "non-object codex jsonl");
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, r#"{"type":"error","message":"oops"}"#),
                Err(CliGatewayError::ProviderReportedError("oops".to_owned()))
            );
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, r#"{"type":"turn.failed","error":{"message":"tf"}}"#),
                Err(CliGatewayError::ProviderReportedError("tf".to_owned()))
            );
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, r#"{"type":"turn.failed"}"#),
                Err(CliGatewayError::ProviderReportedError("turn failed".to_owned()))
            );
            // Stream covering turn.started, error cleared by turn.completed, item.completed (agent_message, message, unknown), top-level agent_message, unknown type!
            let codex_stream = format!(
                "{{\"type\":\"error\"}}\n{{\"type\":\"turn.started\"}}\n{{\"type\":\"other\"}}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"unknown\"}}}}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{msg}\"}}}}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"message\",\"content\":[{{\"text\":\"{msg}\"}},{{\"other\":1}}]}}}}\n{{\"type\":\"agent_message\",\"text\":\"{msg}\"}}\n{{\"type\":\"turn.completed\"}}"
            );
            prop_assert_eq!(extract_cli_assistant_text(CliProviderKind::Codex, &codex_stream), Ok(msg));
            // Empty/non-string/non-object fields in codex stream -> MissingAssistantText!
            let codex_blank = r#"{"type":"item.completed","item":123}
{"type":"item.completed","item":{"type":"message","content":[{"text":"   "}]}}
{"type":"agent_message","text":123}
{"type":"agent_message","text":"   "}"#;
            prop_assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, codex_blank),
                Err(CliGatewayError::MissingAssistantText)
            );
        }
    }
}
