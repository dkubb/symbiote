use core::str::FromStr;

use verin::ClosedSet;

use super::{
    CliArg, CliExecutionMode, CliGatewayError, CliProviderConfig, CliProviderKind, ExtraCliArgs,
    MAX_EXTRA_CLI_ARGS, ModelName, PromptText, build_command_spec,
    build_command_spec_with_output_schema, extract_cli_assistant_text,
};
use crate::env_policy::{
    ChildEnvPolicy, ChildEnvPolicyError, OperationalEnvVarName, SecretEnvVarName,
};
use crate::runner::{ProgramName, WorkingDir};

mod model_name {
    use super::*;

    #[test]
    fn validates_allowed_characters_and_length_bounds() {
        let trimmed = ModelName::try_new("  openai/gpt-5.4:latest_v1  ".to_owned());
        assert_eq!(trimmed.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:latest_v1"));
        assert_eq!(ModelName::from_str("gpt-5.4").as_ref().map(ModelName::as_str), Ok("gpt-5.4"));
        assert!(ModelName::try_new(String::new()).is_err());
        assert!(ModelName::try_new("   ".to_owned()).is_err());
        assert!(ModelName::try_new("a".repeat(129)).is_err());
        assert!(ModelName::try_new("bad model".to_owned()).is_err());
        assert!(schemars::schema_for!(ModelName).as_object().is_some());
    }
}

mod extra_cli_args {
    use super::*;

    #[test]
    fn enforces_bounds_and_round_trips_serde() {
        let empty = ExtraCliArgs::empty();
        assert!(empty.is_empty());
        assert_eq!(ExtraCliArgs::default(), empty);

        let checked = CliArg::from_str("--flag").ok().map(|arg| {
            let valid = ExtraCliArgs::try_new(vec![arg.clone()]);
            assert_eq!(valid.as_ref().map(ExtraCliArgs::as_slice), Ok(&[arg.clone()][..]));
            let encoded = valid.as_ref().ok().and_then(|v| serde_json::to_string(v).ok());
            assert_eq!(
                encoded.as_deref().and_then(|s| serde_json::from_str::<ExtraCliArgs>(s).ok()),
                valid.ok()
            );

            let too_many = ExtraCliArgs::try_new(vec![arg; MAX_EXTRA_CLI_ARGS + 1]);
            assert!(too_many.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(err) = too_many {
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        });
        assert_eq!(checked, Some(()));
        assert!(CliArg::try_new(String::new()).is_err());
        assert!(CliArg::try_new("bad\narg".to_owned()).is_err());
        assert!(schemars::schema_for!(ExtraCliArgs).as_object().is_some());
    }

    #[test]
    fn rejects_reserved_schema_flags_in_constructor_and_serde() {
        for reserved in [
            "--json-schema",
            "--json-schema={}",
            "--json-schema=",
            "--output-schema",
            "--output-schema=/tmp/custom.json",
            "--output-schema=",
        ] {
            if let Ok(arg) = CliArg::from_str(reserved) {
                let err = ExtraCliArgs::try_new(vec![arg]);
                assert!(
                    err.as_ref().is_err_and(|e| e.to_string().contains("reserved")),
                    "expected reserved flag error for `{reserved}`"
                );
            }
            let json_arr = serde_json::json!([reserved]).to_string();
            assert!(
                serde_json::from_str::<ExtraCliArgs>(&json_arr).is_err(),
                "serde must reject reserved flag `{reserved}`"
            );
            let cfg_json = serde_json::json!({
                "provider": "codex",
                "program": "codex",
                "extra_args": [reserved],
            })
            .to_string();
            assert!(
                serde_json::from_str::<CliProviderConfig>(&cfg_json).is_err(),
                "CliProviderConfig serde must reject reserved flag `{reserved}`"
            );
        }

        // Unrelated flags sharing a prefix remain permitted.
        for allowed in ["--json-schema-note", "--output-schema-dir"] {
            if let Ok(arg) = CliArg::from_str(allowed) {
                assert!(ExtraCliArgs::try_new(vec![arg]).is_ok());
            }
        }
    }
}

mod prompt_text {
    use super::*;

    #[test]
    fn enforces_non_empty_and_upper_byte_bounds() {
        let ok = PromptText::from_str("Execute Job 1\nwith details");
        assert_eq!(ok.as_ref().map(PromptText::as_str), Ok("Execute Job 1\nwith details"));
        assert!(PromptText::try_new(String::new()).is_err());
        assert!(PromptText::try_new("a".repeat(131_073)).is_err());
        assert!(schemars::schema_for!(PromptText).as_object().is_some());
    }

    mod into_command_stdin {
        use super::*;

        #[test]
        fn converts_any_valid_prompt_infallibly_preserving_bytes() {
            let prompt = PromptText::from_str("Execute bounded prompt\nline 2");
            assert!(prompt.is_ok());
            if let Ok(prompt) = prompt {
                let borrowed = crate::runner::CommandStdin::from(&prompt);
                let owned = crate::runner::CommandStdin::from(prompt.clone());
                let via_method = prompt.into_command_stdin();
                assert_eq!(borrowed.as_str(), "Execute bounded prompt\nline 2");
                assert_eq!(owned, borrowed);
                assert_eq!(via_method, borrowed);
            }
        }
    }
}

mod cli_provider_kind {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values_and_default_programs() {
        assert_eq!(CliProviderKind::members(), &[CliProviderKind::Agy, CliProviderKind::Codex]);
        for (idx, &kind) in CliProviderKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(CliProviderKind::verus_from_index(idx), Some(kind));
            assert_eq!(CliProviderKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(CliProviderKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(CliProviderKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(kind.default_program().as_str(), kind.as_str());
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(CliProviderKind::verus_from_index(2), None);
        assert_eq!(CliProviderKind::verus_parse_bytes(b"unknown"), None);
        assert!(CliProviderKind::parse("unknown").is_err());
        assert!(CliProviderKind::from_str("unknown").is_err());
        assert!(schemars::schema_for!(CliProviderKind).as_object().is_some());
    }

    mod default_env_policy {
        use super::*;

        #[test]
        fn selects_zero_secret_operational_policy_per_provider() {
            let agy = CliProviderKind::Agy.default_env_policy();
            assert_eq!(agy, ChildEnvPolicy::network_proxy_and_ca());
            assert!(!agy.allows_any_secret());

            let codex = CliProviderKind::Codex.default_env_policy();
            assert_eq!(codex, ChildEnvPolicy::codex_operational());
            assert!(!codex.allows_any_secret());
        }
    }
}

mod cli_execution_mode {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values_and_defaults_to_read_only() {
        assert_eq!(CliExecutionMode::default(), CliExecutionMode::ReadOnly);
        assert_eq!(
            CliExecutionMode::members(),
            &[CliExecutionMode::ReadOnly, CliExecutionMode::WorkspaceWrite]
        );
        assert_eq!(CliExecutionMode::ReadOnly.as_str(), "read-only");
        assert_eq!(CliExecutionMode::WorkspaceWrite.as_str(), "workspace-write");
        for (idx, &mode) in CliExecutionMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(*mode.refined_index().as_inner(), idx);
            assert_eq!(CliExecutionMode::verus_from_index(idx), Some(mode));
            assert_eq!(CliExecutionMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
            assert_eq!(CliExecutionMode::parse(mode.as_str()), Ok(mode));
            assert_eq!(CliExecutionMode::from_str(mode.as_str()), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
            let encoded = serde_json::to_string(&mode);
            assert_eq!(
                encoded.ok().and_then(|s| serde_json::from_str::<CliExecutionMode>(&s).ok()),
                Some(mode)
            );
        }
        assert_eq!(CliExecutionMode::verus_from_index(2), None);
        assert_eq!(CliExecutionMode::verus_parse_bytes(b"full-access"), None);
        assert!(CliExecutionMode::parse("full-access").is_err());
        assert!(CliExecutionMode::from_str("read_only").is_err());
        assert!(serde_json::from_str::<CliExecutionMode>(r#""full-access""#).is_err());
        assert!(schemars::schema_for!(CliExecutionMode).as_object().is_some());
    }
}

mod cli_provider_config {
    use super::*;
    use crate::runner::CliTimeoutSecs;

    #[test]
    fn constructs_path_resolved_defaults_and_round_trips_json() {
        let agy = CliProviderConfig::agy();
        assert_eq!(agy.provider, CliProviderKind::Agy);
        assert_eq!(agy.provider.schema_profile(), crate::envelope::ResponseSchemaProfile::Standard);
        assert_eq!(agy.program, ProgramName::AGY);
        assert_eq!(agy.execution_mode, CliExecutionMode::ReadOnly);
        assert_eq!(agy.extra_args, ExtraCliArgs::empty());
        assert_eq!(agy.model, None);
        assert_eq!(agy.working_dir, None);
        assert_eq!(agy.timeout_secs, CliTimeoutSecs::DEFAULT);

        let agy_write = agy
            .clone()
            .with_execution_mode(CliExecutionMode::WorkspaceWrite)
            .with_timeout_secs(CliTimeoutSecs::const_new::<45>());
        assert_eq!(agy_write.execution_mode, CliExecutionMode::WorkspaceWrite);
        assert_eq!(agy_write.timeout_secs, CliTimeoutSecs::const_new::<45>());

        let codex = CliProviderConfig::codex();
        assert_eq!(codex.provider, CliProviderKind::Codex);
        assert_eq!(
            codex.provider.schema_profile(),
            crate::envelope::ResponseSchemaProfile::OpenAiStrict
        );
        assert_eq!(codex.program, ProgramName::CODEX);
        assert_eq!(codex.execution_mode, CliExecutionMode::ReadOnly);
        assert_eq!(codex.timeout_secs, CliTimeoutSecs::DEFAULT);
        let codex_write = codex.with_execution_mode(CliExecutionMode::WorkspaceWrite);
        assert_eq!(codex_write.execution_mode, CliExecutionMode::WorkspaceWrite);

        let encoded = serde_json::to_string(&agy_write);
        assert_eq!(
            encoded.ok().and_then(|s| serde_json::from_str::<CliProviderConfig>(&s).ok()),
            Some(agy_write)
        );
        assert_eq!(
            serde_json::from_str::<CliProviderConfig>(r#"{"provider":"agy","program":"agy"}"#).ok(),
            Some(agy)
        );
        assert!(
            serde_json::from_str::<CliProviderConfig>(
                r#"{"provider":"agy","program":"agy","extra_field":1}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CliProviderConfig>(
                r#"{"provider":"agy","program":"agy","execution_mode":"invalid"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CliProviderConfig>(
                r#"{"provider":"agy","program":"agy","timeout_secs":0}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CliProviderConfig>(
                r#"{"provider":"codex","program":"codex","env_policy":{"operational_vars":["OPENAI_API_KEY"]}}"#
            )
            .is_err()
        );
        assert_eq!(
            serde_json::from_str::<CliProviderConfig>(r#"{"provider":"codex","program":"codex"}"#)
                .ok(),
            Some(CliProviderConfig::codex())
        );
    }

    mod with_env_policy {
        use super::*;

        #[test]
        fn overrides_scoped_env_policy() {
            let cfg = CliProviderConfig::agy().with_env_policy(ChildEnvPolicy::minimal());
            assert_eq!(cfg.env_policy, ChildEnvPolicy::minimal());
        }
    }

    mod try_with_operational_env_var {
        use super::*;

        #[test]
        fn adds_non_secret_operational_var_and_propagates_capacity_error() {
            let added = OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS")
                .ok()
                .and_then(|v| CliProviderConfig::codex().try_with_operational_env_var(v).ok());
            assert_eq!(
                added.as_ref().map(|c| {
                    c.env_policy
                        .operational_vars()
                        .iter()
                        .map(OperationalEnvVarName::as_str)
                        .collect::<Vec<_>>()
                }),
                Some(vec!["NODE_EXTRA_CA_CERTS"])
            );

            let full = (0..crate::MAX_OPERATIONAL_ENV_VARS).try_fold(
                CliProviderConfig::agy(),
                |cfg, idx| {
                    OperationalEnvVarName::try_new(format!("CUSTOM_OP_{idx:02}"))
                        .ok()
                        .and_then(|v| cfg.try_with_operational_env_var(v).ok())
                },
            );
            let overflow = full
                .zip(OperationalEnvVarName::try_new("OVERFLOW_OP").ok())
                .map(|(cfg, v)| cfg.try_with_operational_env_var(v));
            assert_eq!(
                overflow,
                Some(Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: crate::MAX_OPERATIONAL_ENV_VARS + 1
                }))
            );
        }
    }

    mod try_with_secret_env_var {
        use super::*;

        #[test]
        fn scopes_opt_in_secret_to_declaring_provider_and_propagates_capacity_error() {
            let codex = SecretEnvVarName::try_new("OPENAI_API_KEY")
                .ok()
                .and_then(|v| CliProviderConfig::codex().try_with_secret_env_var(v).ok());
            assert_eq!(codex.as_ref().map(|c| c.env_policy.allows_any_secret()), Some(true));
            let agy = CliProviderConfig::agy();
            assert!(!agy.env_policy.allows_any_secret());

            let full =
                (0..crate::MAX_SECRET_ENV_VARS).try_fold(CliProviderConfig::codex(), |cfg, idx| {
                    SecretEnvVarName::try_new(format!("SECRET_KEY_{idx:02}"))
                        .ok()
                        .and_then(|v| cfg.try_with_secret_env_var(v).ok())
                });
            let overflow = full
                .zip(SecretEnvVarName::try_new("OVERFLOW_API_KEY").ok())
                .map(|(cfg, v)| cfg.try_with_secret_env_var(v));
            assert_eq!(
                overflow,
                Some(Err(ChildEnvPolicyError::TooManySecretVars {
                    actual: crate::MAX_SECRET_ENV_VARS + 1
                }))
            );
        }
    }
}

mod cli_gateway_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            CliGatewayError::EmptyOutput,
            CliGatewayError::ProviderReportedError("model missing".to_owned()),
            CliGatewayError::MalformedProviderOutput("bad json".to_owned()),
            CliGatewayError::MissingAssistantText,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod build_command_spec {
    use super::*;

    #[test]
    fn builds_exact_agy_and_codex_invocations() {
        let setup = ModelName::from_str("gemini-3.1-pro")
            .ok()
            .zip(
                CliArg::from_str("--print-timeout")
                    .ok()
                    .zip(CliArg::from_str("2m").ok())
                    .and_then(|(a, b)| ExtraCliArgs::try_new(vec![a, b]).ok()),
            )
            .zip(WorkingDir::from_str("/workspace/repo").ok())
            .zip(PromptText::from_str("--leading-dash prompt").ok())
            .zip(ModelName::from_str("gpt-5.4").ok())
            .zip(
                CliArg::from_str("--skip-git-repo-check")
                    .ok()
                    .and_then(|a| ExtraCliArgs::try_new(vec![a]).ok()),
            )
            .zip(PromptText::from_str("structured prompt").ok())
            .zip(PromptText::from_str("hi").ok());

        let checked = setup.map(
            |(
                (
                    (((((agy_model, agy_extra), dir), dash_prompt), codex_model), codex_extra),
                    structured_prompt,
                ),
                hi,
            )| {
                let mut agy_cfg = CliProviderConfig::agy();
                agy_cfg.model = Some(agy_model);
                agy_cfg.extra_args = agy_extra;
                agy_cfg.working_dir = Some(dir);

                let expected_schema = crate::envelope::provider_response_json_schema().to_string();
                let agy_spec = build_command_spec(&agy_cfg, &dash_prompt);
                assert_eq!(agy_spec.program.as_str(), "agy");
                assert_eq!(
                    agy_spec.args.as_slice(),
                    &[
                        "--sandbox",
                        "--output-format",
                        "json",
                        "--mode",
                        "plan",
                        "--json-schema",
                        expected_schema.as_str(),
                        "--model",
                        "gemini-3.1-pro",
                        "--print-timeout",
                        "2m",
                        "--print=--leading-dash prompt",
                    ]
                );
                assert_eq!(agy_spec.stdin.as_str(), "");
                assert_eq!(
                    agy_spec.working_dir.as_ref().map(WorkingDir::as_str),
                    Some("/workspace/repo")
                );

                let mut codex_cfg = CliProviderConfig::codex();
                codex_cfg.model = Some(codex_model);
                codex_cfg.extra_args = codex_extra;

                let codex_spec = build_command_spec(&codex_cfg, &structured_prompt);
                assert_eq!(codex_spec.program.as_str(), "codex");
                assert_eq!(
                    codex_spec.args.as_slice(),
                    &[
                        "exec",
                        "--json",
                        "--ephemeral",
                        "--sandbox",
                        "read-only",
                        "--color",
                        "never",
                        "--model",
                        "gpt-5.4",
                        "--skip-git-repo-check",
                        "-",
                    ]
                );
                assert_eq!(codex_spec.stdin.as_str(), "structured prompt");
                assert_eq!(codex_spec.working_dir, None);

                let minimal_agy = build_command_spec(&CliProviderConfig::agy(), &hi);
                assert!(!minimal_agy.args.iter().any(|arg| arg == "--model"));
                assert_eq!(minimal_agy.args.get(5).map(String::as_str), Some("--json-schema"));
                assert_eq!(
                    minimal_agy.args.get(6).map(String::as_str),
                    Some(expected_schema.as_str())
                );
                let minimal_codex = build_command_spec(&CliProviderConfig::codex(), &hi);
                assert!(!minimal_codex.args.iter().any(|arg| arg == "--model"));
                assert!(!minimal_codex.args.iter().any(|arg| arg == "--json-schema"));
            },
        );
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn builds_workspace_write_agy_and_codex_invocations() {
        let checked = PromptText::from_str("hi").ok().map(|hi| {
            let expected_schema = crate::envelope::provider_response_json_schema().to_string();
            let agy_write_spec = build_command_spec(
                &CliProviderConfig::agy().with_execution_mode(CliExecutionMode::WorkspaceWrite),
                &hi,
            );
            assert_eq!(
                agy_write_spec.args.as_slice(),
                &[
                    "--sandbox",
                    "--output-format",
                    "json",
                    "--mode",
                    "auto",
                    "--json-schema",
                    expected_schema.as_str(),
                    "--print=hi",
                ]
            );
            assert_eq!(agy_write_spec.stdin.as_str(), "");

            let codex_write_spec = build_command_spec(
                &CliProviderConfig::codex().with_execution_mode(CliExecutionMode::WorkspaceWrite),
                &hi,
            );
            assert_eq!(
                codex_write_spec.args.as_slice(),
                &[
                    "exec",
                    "--json",
                    "--ephemeral",
                    "--sandbox",
                    "workspace-write",
                    "--color",
                    "never",
                    "-",
                ]
            );
            assert_eq!(codex_write_spec.stdin.as_str(), "hi");
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn preserves_maximum_extra_args_and_prompt_without_fallback() {
        let max_extra = CliArg::from_str("--flag")
            .ok()
            .and_then(|arg| ExtraCliArgs::try_new(vec![arg; MAX_EXTRA_CLI_ARGS]).ok());
        let max_prompt = PromptText::try_new("x".repeat(super::super::MAX_PROMPT_BYTES)).ok();
        let model = ModelName::from_str("gpt-5.4").ok();

        let checked = max_extra.zip(max_prompt).zip(model).map(|((extra, prompt), model)| {
            let mut agy_cfg = CliProviderConfig::agy();
            agy_cfg.model = Some(model.clone());
            agy_cfg.extra_args = extra.clone();
            let agy_spec = build_command_spec(&agy_cfg, &prompt);
            assert_eq!(agy_spec.args.len(), 5 + 2 + 2 + MAX_EXTRA_CLI_ARGS + 1);
            assert_eq!(agy_spec.stdin.as_str(), "");

            let mut codex_cfg = CliProviderConfig::codex();
            codex_cfg.model = Some(model);
            codex_cfg.extra_args = extra;
            let codex_spec = build_command_spec(&codex_cfg, &prompt);
            assert_eq!(codex_spec.args.len(), 7 + 2 + MAX_EXTRA_CLI_ARGS + 1);
            assert_eq!(codex_spec.stdin.as_str().len(), super::super::MAX_PROMPT_BYTES);

            if let Ok(schema_path) = CliArg::from_str("/tmp/symbiote-schema.json") {
                let codex_with_schema =
                    build_command_spec_with_output_schema(&codex_cfg, &prompt, Some(&schema_path));
                assert_eq!(codex_with_schema.args.len(), 7 + 2 + 2 + MAX_EXTRA_CLI_ARGS + 1);
                assert_eq!(
                    codex_with_schema.args.get(7).map(String::as_str),
                    Some("--output-schema")
                );
                assert_eq!(
                    codex_with_schema.args.get(8).map(String::as_str),
                    Some("/tmp/symbiote-schema.json")
                );
                // Agy continues using inline --json-schema regardless of output_schema_path.
                let agy_with_schema =
                    build_command_spec_with_output_schema(&agy_cfg, &prompt, Some(&schema_path));
                assert_eq!(agy_with_schema, agy_spec);
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod extract_cli_assistant_text {
    use super::*;

    #[test]
    fn extracts_agy_plain_json_receipt_structured_output_and_stream_json() {
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, "   \n "),
            Err(CliGatewayError::EmptyOutput)
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Agy,
                "```json\n{\"outcome\":1,\"context_delta\":[]}\n```"
            ),
            Ok("```json\n{\"outcome\":1,\"context_delta\":[]}\n```".to_owned())
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, r#"{"outcome":1,"context_delta":[]}"#),
            Ok(r#"{"outcome":1,"context_delta":[]}"#.to_owned())
        );

        let receipt_resp = r#"{"status":"SUCCESS","conversation_id":"c-1","response":"{\"outcome\":1,\"context_delta\":[\"ok\"]}"}"#;
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, receipt_resp),
            Ok(r#"{"outcome":1,"context_delta":["ok"]}"#.to_owned())
        );

        let receipt_structured = r#"{"status":"SUCCESS","conversation_id":"c-2","response":"prose","structured_output":{"outcome":2,"context_delta":[]}}"#;
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, receipt_structured),
            Ok(r#"{"context_delta":[],"outcome":2}"#.to_owned())
        );

        let stream_ok = concat!(
            "{\"event\":\"turn_start\"}\n",
            "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"c-3\",\"response\":\"{\\\"outcome\\\":3,\\\"context_delta\\\":[]}\"}}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, stream_ok),
            Ok(r#"{"outcome":3,"context_delta":[]}"#.to_owned())
        );

        let single_line_event =
            r#"{"event":"result","result":{"status":"SUCCESS","response":"done"}}"#;
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, single_line_event),
            Ok("done".to_owned())
        );

        // Error and malformed agy cases.
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Agy,
                r#"{"status":"ERROR","error":"unknown model"}"#
            ),
            Err(CliGatewayError::ProviderReportedError("unknown model".to_owned()))
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Agy,
                r#"{"status":"SUCCESS","response":"   "}"#
            ),
            Err(CliGatewayError::MissingAssistantText)
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"progress\"}\n"),
            Err(CliGatewayError::MissingAssistantText)
        );
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"result\"}\n"),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, "{not-valid-json"),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"x\"}\nnot-json"),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"x\"}\n[]"),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        // Duplicate keys in agy structured_output receipt and stream-json must fail closed.
        let dup_receipt = r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[],"expansion":{"PatternRef":{"id":"review","version":1,"version":null}}}}"#;
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, dup_receipt),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        let dup_stream = format!(r#"{{"event":"result","result":{dup_receipt}}}"#);
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, &dup_stream),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
    }

    #[test]
    fn rejects_non_string_status_missing_status_and_unknown_agy_receipt_objects() {
        for non_string_status in [
            r#"{"status":500,"response":"ok"}"#,
            r#"{"status":false,"structured_output":{"outcome":1,"context_delta":[]}}"#,
            r#"{"status":null,"response":"ok"}"#,
            r#"{"status":{},"response":"ok"}"#,
            r#"{"event":"result","result":{"status":500,"response":"ok"}}"#,
        ] {
            assert!(
                matches!(
                    extract_cli_assistant_text(CliProviderKind::Agy, non_string_status),
                    Err(CliGatewayError::MalformedProviderOutput(ref msg))
                        if msg.contains("status")
                ),
                "expected MalformedProviderOutput for `{non_string_status}`"
            );
        }

        for missing_status in
            [r#"{"response":"ok"}"#, r#"{"structured_output":{"outcome":1,"context_delta":[]}}"#]
        {
            assert!(
                matches!(
                    extract_cli_assistant_text(CliProviderKind::Agy, missing_status),
                    Err(CliGatewayError::MalformedProviderOutput(ref msg))
                        if msg.contains("missing string `status`")
                ),
                "expected missing-status MalformedProviderOutput for `{missing_status}`"
            );
        }

        for unknown_obj in [
            "{}",
            r#"{"foo":"bar"}"#,
            r#"{"error":"rate limited"}"#,
            r#"{"conversation_id":"c-1"}"#,
            r#"{"outcome":1,"context_delta":[],"unexpected":true}"#,
        ] {
            assert!(
                matches!(
                    extract_cli_assistant_text(CliProviderKind::Agy, unknown_obj),
                    Err(CliGatewayError::MalformedProviderOutput(ref msg))
                        if msg.contains("unrecognized JSON receipt")
                ),
                "expected unrecognized receipt error for `{unknown_obj}`"
            );
        }
    }

    #[test]
    fn extracts_codex_plain_json_and_jsonl_events() {
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, ""),
            Err(CliGatewayError::EmptyOutput)
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                "```json\n{\"outcome\":1,\"context_delta\":[]}\n```"
            ),
            Ok("```json\n{\"outcome\":1,\"context_delta\":[]}\n```".to_owned())
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                r#"{"outcome":1,"context_delta":[]}"#
            ),
            Ok(r#"{"outcome":1,"context_delta":[]}"#.to_owned())
        );

        let jsonl_agent_msg = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"t-1\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"r1\",\"type\":\"reasoning\",\"text\":\"thinking\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"codex-ok\\\"]}\"}}\n",
            "{\"type\":\"turn.completed\"}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, jsonl_agent_msg),
            Ok(r#"{"outcome":1,"context_delta":["codex-ok"]}"#.to_owned())
        );

        let jsonl_content_msg = "{\"type\":\"item.completed\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"metadata\"},{\"type\":\"output_text\",\"text\":\"{\\\"outcome\\\":2,\"},{\"type\":\"output_text\",\"text\":\"\\\"context_delta\\\":[]}\"}]}}\n";
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, jsonl_content_msg),
            Ok(r#"{"outcome":2,"context_delta":[]}"#.to_owned())
        );

        let direct_agent_msg = "{\"type\":\"agent_message\",\"text\":\"direct\"}\n";
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, direct_agent_msg),
            Ok("direct".to_owned())
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                "{\"type\":\"agent_message\",\"text\":\"   \"}\n"
            ),
            Err(CliGatewayError::MissingAssistantText)
        );

        // Error and malformed codex cases.
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                r#"{"type":"error","message":"rate limited"}"#
            ),
            Err(CliGatewayError::ProviderReportedError("rate limited".to_owned()))
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                r#"{"type":"turn.failed","error":{"message":"sandbox denied"}}"#
            ),
            Err(CliGatewayError::ProviderReportedError("sandbox denied".to_owned()))
        );
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                "{\"type\":\"thread.started\"}\n{\"type\":\"turn.completed\"}"
            ),
            Err(CliGatewayError::MissingAssistantText)
        );
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Codex, "{broken"),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Codex, "{\"type\":\"thread.started\"}\n[]"),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        assert!(matches!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"a","text":"b"}}"#
            ),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
    }

    #[test]
    fn recovers_from_transient_codex_stream_retry_error_when_turn_completes() {
        let recovered_stream = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"t-retry\"}\n",
            "{\"type\":\"error\",\"message\":\"Reconnecting... 1/5\"}\n",
            "{\"type\":\"error\",\"message\":\"Reconnecting... 2/5\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"retried-ok\\\"]}\"}}\n",
            "{\"type\":\"turn.completed\"}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, recovered_stream),
            Ok(r#"{"outcome":1,"context_delta":["retried-ok"]}"#.to_owned())
        );

        // An error followed by partial assistant text WITHOUT turn.completed stays fatal.
        let unrecovered_stream = concat!(
            "{\"type\":\"error\",\"message\":\"stream interrupted\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"partial\"}}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, unrecovered_stream),
            Err(CliGatewayError::ProviderReportedError("stream interrupted".to_owned()))
        );

        // An error emitted AFTER turn.completed stays fatal.
        let trailing_error_stream = concat!(
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"ok\"}}\n",
            "{\"type\":\"turn.completed\"}\n",
            "{\"type\":\"error\",\"message\":\"post-turn failure\"}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, trailing_error_stream),
            Err(CliGatewayError::ProviderReportedError("post-turn failure".to_owned()))
        );

        // A genuine turn.failed event is always fatal even after assistant text.
        let failed_turn_stream = concat!(
            "{\"type\":\"error\",\"message\":\"Reconnecting... 1/5\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"draft\"}}\n",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"context limit exceeded\"}}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, failed_turn_stream),
            Err(CliGatewayError::ProviderReportedError("context limit exceeded".to_owned()))
        );
    }

    #[test]
    fn clears_stale_assistant_text_when_new_codex_turn_starts() {
        let empty_recovered_turn = concat!(
            "{\"type\":\"turn.started\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"stale-turn-1\"}}\n",
            "{\"type\":\"error\",\"message\":\"Reconnecting... 1/5\"}\n",
            "{\"type\":\"turn.started\"}\n",
            "{\"type\":\"turn.completed\"}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, empty_recovered_turn),
            Err(CliGatewayError::MissingAssistantText)
        );

        let fresh_recovered_turn = concat!(
            "{\"type\":\"turn.started\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"stale-turn-1\"}}\n",
            "{\"type\":\"turn.started\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"m2\",\"type\":\"agent_message\",\"text\":\"fresh-turn-2\"}}\n",
            "{\"type\":\"turn.completed\"}\n"
        );
        assert_eq!(
            extract_cli_assistant_text(CliProviderKind::Codex, fresh_recovered_turn),
            Ok("fresh-turn-2".to_owned())
        );
    }
}
