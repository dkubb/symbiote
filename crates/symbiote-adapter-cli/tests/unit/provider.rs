use core::str::FromStr;

use symbiote_provider_contract::{
    ModelName, PromptText, ResponseSchemaProfile, provider_response_json_schema,
};
use verin::ClosedSet;

use super::{
    BuiltInOption, CliArg, CliCommandSpecError, CliExecutionMode, CliGatewayError,
    CliProviderConfig, CliProviderKind, ExtraCliArgs, MAX_EXTRA_CLI_ARGS, OutputSchemaPath,
    build_agy_args, build_command_spec, build_command_spec_with_output_schema,
    extract_cli_assistant_text,
};
use crate::env_policy::{
    ChildEnvPolicy, ChildEnvPolicyError, EnvVarName, OperationalEnvVarName, SecretEnvVarName,
};
use crate::runner::{
    CommandArg, LINUX_MAX_ARG_STRLEN, MAX_AGY_PRINT_PROMPT_BYTES, MAX_COMMAND_ARG_BYTES,
    ProgramName, WorkingDir,
};

mod built_in_option {
    use super::*;

    mod wire_str {
        use super::*;

        #[test]
        fn matches_as_str_and_constructs_nul_free_command_arg_for_every_member() {
            for &option in BuiltInOption::members() {
                assert_eq!(option.wire_str(), option.as_str());
                assert!(!option.wire_str().contains('\0'));
                let arg = CommandArg::from(option);
                assert_eq!(arg.as_str(), option.as_str());
            }
        }
    }
}

mod extra_cli_args {
    use super::*;

    mod empty {
        use super::*;

        #[test]
        fn returns_empty_extra_cli_args() {
            let empty = ExtraCliArgs::empty();
            assert!(empty.is_empty());
            assert_eq!(empty.as_slice(), []);
            assert_eq!(ExtraCliArgs::default(), empty);
        }
    }

    mod as_slice {
        use super::*;

        #[test]
        fn borrows_exact_validated_arguments_in_order() {
            let first = CliArg::from_str("--alpha").expect("first");
            let second = CliArg::from_str("--beta=1").expect("second");
            let built = ExtraCliArgs::try_new(vec![first.clone(), second.clone()]).expect("extra");
            assert_eq!(built.as_slice(), &[first, second]);
            assert_eq!(ExtraCliArgs::empty().as_slice(), []);
        }
    }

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

    mod try_new {
        use super::*;

        fn extra_args(args: &[&str]) -> Result<ExtraCliArgs, String> {
            let args = args.iter().map(|arg| CliArg::from_str(arg).map_err(|e| e.to_string()));
            ExtraCliArgs::try_new(args.collect::<Result<_, _>>()?).map_err(|e| e.to_string())
        }

        #[test]
        fn rejects_nul_bytes_in_cli_arg_at_any_position() {
            for nul_arg in ["\0", "\0leading", "mid\0arg", "trailing\0"] {
                assert!(CliArg::try_new(nul_arg.to_owned()).is_err(), "{nul_arg:?}");
            }
        }

        #[test]
        fn refuses_every_argument_that_chooses_a_model() {
            let refused: &[&[&str]] = &[
                &["--model", "x"],
                &["--model=x"],
                &["-m", "x"],
                &["-mx"],
                &["-m=x"],
                &["-model=x"],
                &["--profile", "x"],
                &["--profile=x"],
                &["-p", "x"],
                &["-px"],
                &["--oss"],
                &["--local-provider=ollama"],
                &["--local-provider", "ollama"],
                &["-c", "model=x"],
                &["-cmodel=x"],
                &["-c=model=x"],
                &["--config", "model=x"],
                &["--config=model=x"],
                &["-c", " \"model\" = 'x'"],
                &["-c", "model_provider=x"],
                &["-c", "model_providers.x.base_url='u'"],
                &["-c", "profile=x"],
                &["-c", "profiles.x.model='y'"],
                &["--verbose", "-c", "model=x"],
            ];
            let third = extra_args(&["--verbose", "-c", "model=x"]).expect_err("reserved");
            assert!(third.starts_with("extra CLI argument 3 "), "{third}");
            for args in refused {
                let error = extra_args(args).err().unwrap_or_default();
                assert!(error.contains("`CliProviderConfig.model`"), "{args:?}: {error}");
                let wire = serde_json::json!({
                    "provider": "codex", "program": "codex", "extra_args": args,
                });
                let decoded = serde_json::from_str::<CliProviderConfig>(&wire.to_string());
                let error =
                    decoded.map(drop).map_err(|err| err.to_string()).err().unwrap_or_default();
                assert!(error.contains("`CliProviderConfig.model`"), "{args:?}: {error}");
            }
        }

        #[test]
        fn accepts_arguments_that_only_look_like_a_model_choice() {
            let accepted: &[&[&str]] = &[
                &["--print-timeout", "2m"],
                &["--model-note"],
                &["--profiler"],
                &["-c", "model_reasoning_effort=high"],
                &["--config=model_verbosity=low"],
                &["-c"],
                &["--note", "model=x"],
            ];
            for args in accepted {
                let extra = extra_args(args).unwrap_or_default();
                let kept: Vec<&str> = extra.iter().map(CliArg::as_str).collect();
                assert_eq!(kept, *args);
            }
            let accepted_sequence = ["-c", "model_reasoning_effort=high", "--note", "model=x"];
            assert!(extra_args(&accepted_sequence).is_ok());
            for args in [
                &["-c", "model_providers.x.key=secret"][..],
                &["-msecret"],
                &["-C/secret"],
                &["--profile=secret"],
                &["secret prompt"],
            ] {
                let error = extra_args(args).expect_err("reserved");
                assert!(!error.contains("secret"), "{error}");
            }
        }

        /// A new option of a built command that is not a `BuiltInOption` fails this test.
        #[test]
        fn every_option_of_a_built_command_is_refused_as_an_extra_argument() {
            let prompt = PromptText::from_str("hi").expect("prompt");
            let schema = OutputSchemaPath::from_str("/tmp/schema.json").expect("path");
            let advice = |name: &str| match name {
                "--sandbox" | "--mode" => "`CliProviderConfig.execution_mode`",
                "--model" => "`CliProviderConfig.model`",
                "--print" => "sends and records the prompt",
                _ => "sets the output and its schema",
            };
            let mut seen = std::collections::BTreeSet::new();
            for provider in CliProviderKind::members() {
                for mode in CliExecutionMode::members() {
                    for (model, schema) in [
                        (None, None),
                        (None, Some(&schema)),
                        (Some("m"), None),
                        (Some("m"), Some(&schema)),
                    ] {
                        let mut config =
                            CliProviderConfig::new(*provider).with_execution_mode(*mode);
                        config.model = model.and_then(|name| ModelName::from_str(name).ok());
                        let spec = build_command_spec_with_output_schema(&config, &prompt, schema)
                            .expect("small prompt spec");
                        let options = spec.args.iter().filter(|arg| arg.starts_with("--"));
                        seen.extend(
                            options.filter_map(|arg| arg.split('=').next().map(str::to_owned)),
                        );
                        let short =
                            |arg: &CommandArg| arg.starts_with('-') && !arg.starts_with("--");
                        assert!(spec.args.iter().all(|arg| !short(arg) || arg == "-"));
                    }
                }
            }
            for name in &seen {
                let attached = format!("{name}=v");
                for args in [
                    &[name.as_str()][..],
                    &[&name[1..]],
                    &[name.as_str(), "v"],
                    &[attached.as_str()],
                    &[&name[1..], "v"],
                    &[&attached[1..]],
                    &["--verbose", name.as_str()],
                ] {
                    let error = extra_args(args).err().unwrap_or_default();
                    assert!(error.contains(advice(name)), "{args:?}: {error}");
                }
            }
            let members: std::collections::BTreeSet<String> =
                BuiltInOption::members().iter().map(|option| option.as_str().to_owned()).collect();
            assert_eq!(seen, members);
        }

        #[test]
        fn built_in_options_round_trip_wire_and_closed_set_api() {
            for (idx, &option) in BuiltInOption::members().iter().enumerate() {
                assert_eq!(option.index(), idx);
                assert_eq!(*option.refined_index().as_inner(), idx);
                assert_eq!(BuiltInOption::verus_from_index(idx), Some(option));
                assert_eq!(
                    BuiltInOption::verus_parse_bytes(option.as_str().as_bytes()),
                    Some(option)
                );
                assert_eq!(BuiltInOption::parse(option.as_str()), Ok(option));
                assert_eq!(BuiltInOption::from_str(option.as_str()), Ok(option));
                assert_eq!(option.to_string(), option.as_str());
                let encoded = serde_json::to_string(&option).unwrap_or_default();
                assert_eq!(encoded, format!("\"{}\"", option.as_str()));
                assert_eq!(serde_json::from_str::<BuiltInOption>(&encoded).ok(), Some(option));
            }
            assert_eq!(BuiltInOption::verus_from_index(BuiltInOption::members().len()), None);
            assert_eq!(BuiltInOption::verus_parse_bytes(b"--verbose"), None);
            assert!(BuiltInOption::parse("--verbose").is_err());
            assert!(BuiltInOption::from_str("--verbose").is_err());
            assert!(schemars::schema_for!(BuiltInOption).as_object().is_some());
            for other in ["\"--verbose\"", "\"sandbox\"", "123"] {
                assert!(serde_json::from_str::<BuiltInOption>(other).is_err(), "{other}");
            }
        }

        #[test]
        fn refuses_other_ways_to_set_what_symbiote_sets() {
            let mode = "`CliProviderConfig.execution_mode`";
            let directory = "`CliProviderConfig.working_dir`";
            let prompt = "sends and records the prompt";
            let output = "sets the output and its schema";
            let refused: &[(&[&str], &str)] = &[
                (&["-s", "danger-full-access"], mode),
                (&["-sdanger-full-access"], mode),
                (&["-a", "never"], mode),
                (&["--ask-for-approval=never"], mode),
                (&["--approval-mode", "yolo"], mode),
                (&["--permission-mode", "x"], mode),
                (&["--full-auto"], mode),
                (&["--approve-for-me"], mode),
                (&["--yolo"], mode),
                (&["--dangerously-bypass-approvals-and-sandbox"], mode),
                (&["--dangerously-skip-permissions"], mode),
                (&["-c", "sandbox_mode=\"danger-full-access\""], mode),
                (&["--config=sandbox_workspace_write.network_access=true"], mode),
                (&["-capproval_policy=never"], mode),
                (&["-c", "x.instructions=y"], "instructions"),
                (&["-config", "sandbox_mode=x"], mode),
                (&["-config=sandbox_mode=x"], mode),
                (&["--config", "default_permissions=x"], mode),
                (&["-c", "permissions.x=1"], mode),
                (&["-c", "projects.\"/x\".trust_level=\"trusted\""], mode),
                (&["-C", "/elsewhere"], directory),
                (&["-C/elsewhere"], directory),
                (&["--cd", "/elsewhere"], directory),
                (&["--cwd=/elsewhere"], directory),
                (&["--working-dir", "/elsewhere"], directory),
                (&["--add-dir", "/elsewhere"], directory),
                (&["-c", "developer_instructions=x"], "instructions of the task route"),
                (&["-c", "model_instructions_file=x"], "instructions of the task route"),
                (&["--prompt", "x"], prompt),
                (&["--prompt-interactive=x"], prompt),
                (&["--input-format=stream-json"], prompt),
                (&["--settings", "{}"], "fields of `CliProviderConfig`"),
                (&["-o", "result.txt"], output),
                (&["-oresult.txt"], output),
                (&["--output-last-message=result.txt"], output),
                (&["--output-last-message", "result.txt"], output),
                (&["--experimental-json"], output),
                (&["--ignore-rules"], mode),
                (&["--trust"], mode),
                (&["--bypass-hook-trust"], mode),
                (&["--worktree"], directory),
                (&["-"], prompt),
                (&["--verbose", "--", "x"], prompt),
                (&["other prompt"], prompt),
                (&["-c", "model_reasoning_effort=high", "other prompt"], prompt),
                (&["--color-scheme=x", "other prompt"], prompt),
            ];
            for (args, setting) in refused {
                let error = extra_args(args).err().unwrap_or_default();
                assert!(error.contains(setting), "{args:?}: {error}");
            }
        }

        #[test]
        fn refuses_a_word_after_an_option_that_takes_no_value() {
            for switch in ["--skip-git-repo-check", "--ignore-user-config", "--strict-config"] {
                assert!(extra_args(&[switch]).is_ok());
                let error = extra_args(&[switch, "other instructions", "-x"]).expect_err("prompt");
                assert!(error.starts_with("extra CLI argument 2 "), "{error}");
                assert!(error.contains("sends and records the prompt"), "{error}");
            }
        }

        /// A word after an unknown option without `=` may be its value, so it isn't refused.
        #[test]
        fn accepts_a_word_that_may_be_the_value_of_an_option() {
            for args in [&["--note", "other prompt"][..], &["--image", "a.png", "b.png"]] {
                let extra = extra_args(args).unwrap_or_default();
                let kept: Vec<&str> = extra.iter().map(CliArg::as_str).collect();
                assert_eq!(kept, *args);
            }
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
                let parsed_arg = CliArg::from_str(reserved);
                assert!(parsed_arg.is_ok(), "expected valid CliArg for `{reserved}`");
                if let Ok(arg) = parsed_arg {
                    let err = ExtraCliArgs::try_new(vec![arg]);
                    assert!(
                        err.as_ref().is_err_and(|e| e.to_string().contains("reserved")),
                        "expected reserved flag error for `{reserved}`"
                    );
                }
                let json_arr = serde_json::json!([reserved]).to_string();
                assert!(
                    serde_json::from_str::<ExtraCliArgs>(&json_arr)
                        .as_ref()
                        .is_err_and(|e| e.to_string().contains("reserved")),
                    "serde must reject reserved flag `{reserved}`"
                );
                let cfg_json = serde_json::json!({
                    "provider": "codex",
                    "program": "codex",
                    "extra_args": [reserved],
                })
                .to_string();
                assert!(
                    serde_json::from_str::<CliProviderConfig>(&cfg_json)
                        .as_ref()
                        .is_err_and(|e| e.to_string().contains("reserved")),
                    "CliProviderConfig serde must reject reserved flag `{reserved}`"
                );
            }

            // Unrelated flags sharing a prefix remain permitted.
            for allowed in ["--json-schema-note", "--output-schema-dir"] {
                let parsed_arg = CliArg::from_str(allowed);
                assert!(parsed_arg.is_ok(), "expected valid CliArg for `{allowed}`");
                if let Ok(arg) = parsed_arg {
                    let built = ExtraCliArgs::try_new(vec![arg.clone()]);
                    assert_eq!(built.as_ref().map(ExtraCliArgs::as_slice), Ok(&[arg][..]));
                }
            }

            let fill_arg = CliArg::from_str("--flag");
            assert!(fill_arg.is_ok());
            if let Ok(arg) = fill_arg {
                let too_many = ExtraCliArgs::try_new(vec![arg; MAX_EXTRA_CLI_ARGS + 1]);
                assert!(too_many.as_ref().is_err_and(|e| !e.to_string().is_empty()));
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

    mod max_prompt_bytes {
        use super::*;

        #[test]
        fn caps_agy_at_131063_and_preserves_131072_for_codex() {
            assert_eq!(CliProviderKind::Agy.max_prompt_bytes(), MAX_AGY_PRINT_PROMPT_BYTES);
            assert_eq!(CliProviderKind::Agy.max_prompt_bytes(), 131_063);
            assert_eq!(
                CliProviderKind::Codex.max_prompt_bytes(),
                symbiote_provider_contract::MAX_PROMPT_BYTES
            );
            assert_eq!(CliProviderKind::Codex.max_prompt_bytes(), 131_072);
        }
    }

    mod schema_profile {
        use super::*;

        #[test]
        fn selects_standard_for_agy_and_openai_strict_for_codex() {
            assert_eq!(CliProviderKind::Agy.schema_profile(), ResponseSchemaProfile::Standard);
            assert_eq!(
                CliProviderKind::Codex.schema_profile(),
                ResponseSchemaProfile::OpenAiStrict
            );
            assert_eq!(
                CliProviderKind::Agy.schema_profile().json_schema(),
                provider_response_json_schema()
            );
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

    mod new {
        use super::*;

        #[test]
        fn constructs_path_resolved_defaults_with_provider_env_policy() {
            let agy = CliProviderConfig::new(CliProviderKind::Agy);
            assert_eq!(agy.provider, CliProviderKind::Agy);
            assert_eq!(agy.provider.schema_profile(), ResponseSchemaProfile::Standard);
            assert_eq!(agy.program, ProgramName::AGY);
            assert_eq!(agy.execution_mode, CliExecutionMode::ReadOnly);
            assert_eq!(agy.extra_args, ExtraCliArgs::empty());
            assert_eq!(agy.model, None);
            assert_eq!(agy.working_dir, None);
            assert_eq!(agy.timeout_secs, CliTimeoutSecs::DEFAULT);
            assert_eq!(agy.env_policy, ChildEnvPolicy::network_proxy_and_ca());
            assert!(!agy.env_policy.allows_any_secret());

            let codex = CliProviderConfig::new(CliProviderKind::Codex);
            assert_eq!(codex.provider, CliProviderKind::Codex);
            assert_eq!(codex.provider.schema_profile(), ResponseSchemaProfile::OpenAiStrict);
            assert_eq!(codex.program, ProgramName::CODEX);
            assert_eq!(codex.execution_mode, CliExecutionMode::ReadOnly);
            assert_eq!(codex.extra_args, ExtraCliArgs::empty());
            assert_eq!(codex.model, None);
            assert_eq!(codex.working_dir, None);
            assert_eq!(codex.timeout_secs, CliTimeoutSecs::DEFAULT);
            assert_eq!(codex.env_policy, ChildEnvPolicy::codex_operational());
            assert!(!codex.env_policy.allows_any_secret());
        }
    }

    mod agy {
        use super::*;

        #[test]
        fn constructs_default_agy_provider_config() {
            let cfg = CliProviderConfig::agy();
            assert_eq!(cfg, CliProviderConfig::new(CliProviderKind::Agy));
            assert_eq!(cfg.provider, CliProviderKind::Agy);
            assert_eq!(cfg.program, ProgramName::AGY);
            assert_eq!(cfg.env_policy, ChildEnvPolicy::network_proxy_and_ca());
        }
    }

    mod codex {
        use super::*;

        #[test]
        fn constructs_default_codex_provider_config() {
            let cfg = CliProviderConfig::codex();
            assert_eq!(cfg, CliProviderConfig::new(CliProviderKind::Codex));
            assert_eq!(cfg.provider, CliProviderKind::Codex);
            assert_eq!(cfg.program, ProgramName::CODEX);
            assert_eq!(cfg.env_policy, ChildEnvPolicy::codex_operational());
        }
    }

    mod with_execution_mode {
        use super::*;

        #[test]
        fn overrides_sandbox_execution_mode_without_changing_other_fields() {
            let agy = CliProviderConfig::agy();
            let agy_write = agy.clone().with_execution_mode(CliExecutionMode::WorkspaceWrite);
            assert_eq!(agy_write.execution_mode, CliExecutionMode::WorkspaceWrite);
            assert_eq!(agy_write.provider, agy.provider);
            assert_eq!(agy_write.program, agy.program);
            assert_eq!(agy_write.env_policy, agy.env_policy);

            let codex_write =
                CliProviderConfig::codex().with_execution_mode(CliExecutionMode::WorkspaceWrite);
            assert_eq!(codex_write.execution_mode, CliExecutionMode::WorkspaceWrite);
        }
    }

    mod with_timeout_secs {
        use super::*;

        #[test]
        fn overrides_timeout_secs_without_changing_other_fields() {
            let base = CliProviderConfig::agy();
            let updated = base.clone().with_timeout_secs(CliTimeoutSecs::const_new::<45>());
            assert_eq!(updated.timeout_secs, CliTimeoutSecs::const_new::<45>());
            assert_eq!(updated.provider, base.provider);
            assert_eq!(updated.execution_mode, base.execution_mode);
            assert_eq!(updated.env_policy, base.env_policy);
        }
    }

    mod with_env_policy {
        use super::*;

        #[test]
        fn overrides_scoped_env_policy() {
            let base = CliProviderConfig::agy();
            let cfg = base.clone().with_env_policy(ChildEnvPolicy::minimal());
            assert_eq!(cfg.env_policy, ChildEnvPolicy::minimal());
            assert_eq!(cfg.provider, base.provider);
            assert_eq!(cfg.program, base.program);
            assert_eq!(cfg.timeout_secs, base.timeout_secs);

            let custom =
                CliProviderConfig::codex().with_env_policy(ChildEnvPolicy::network_proxy_and_ca());
            assert_eq!(custom.env_policy, ChildEnvPolicy::network_proxy_and_ca());
        }
    }

    mod try_with_operational_env_var {
        use super::*;

        #[test]
        fn adds_non_secret_operational_var_and_propagates_capacity_error() {
            let op = OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS");
            assert!(op.is_ok());
            if let Ok(var) = op {
                let added = CliProviderConfig::codex().try_with_operational_env_var(var);
                assert!(added.is_ok());
                if let Ok(cfg) = added {
                    assert_eq!(
                        cfg.env_policy
                            .operational_vars()
                            .iter()
                            .map(OperationalEnvVarName::as_str)
                            .collect::<Vec<_>>(),
                        vec!["NODE_EXTRA_CA_CERTS"]
                    );
                    assert_eq!(
                        cfg.env_policy.profiles(),
                        ChildEnvPolicy::codex_operational().profiles()
                    );
                    assert!(!cfg.env_policy.allows_any_secret());
                    let parsed = EnvVarName::try_new("NODE_EXTRA_CA_CERTS");
                    assert_eq!(parsed.as_ref().map(|n| cfg.env_policy.allows_env_var(n)), Ok(true));
                }
            }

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
            let sec = SecretEnvVarName::try_new("OPENAI_API_KEY");
            assert!(sec.is_ok());
            if let Ok(var) = sec {
                let codex = CliProviderConfig::codex().try_with_secret_env_var(var);
                assert!(codex.is_ok());
                if let Ok(cfg) = codex {
                    assert!(cfg.env_policy.allows_any_secret());
                    assert_eq!(
                        cfg.env_policy
                            .secret_vars()
                            .iter()
                            .map(SecretEnvVarName::as_str)
                            .collect::<Vec<_>>(),
                        vec!["OPENAI_API_KEY"]
                    );
                    let openai = EnvVarName::try_new("OPENAI_API_KEY");
                    assert_eq!(openai.as_ref().map(|n| cfg.env_policy.allows_env_var(n)), Ok(true));
                    let agy = CliProviderConfig::agy();
                    assert!(!agy.env_policy.allows_any_secret());
                    assert_eq!(
                        openai.as_ref().map(|n| agy.env_policy.allows_env_var(n)),
                        Ok(false)
                    );
                }
            }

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

    mod serde {
        use super::*;

        mod deserialize {
            use super::*;

            #[test]
            fn round_trips_json_defaults_provider_policy_and_rejects_invalid_fields() {
                let agy = CliProviderConfig::agy();
                let agy_write = agy
                    .clone()
                    .with_execution_mode(CliExecutionMode::WorkspaceWrite)
                    .with_timeout_secs(CliTimeoutSecs::const_new::<45>());

                let encoded = serde_json::to_string(&agy_write);
                assert_eq!(
                    encoded.ok().and_then(|s| serde_json::from_str::<CliProviderConfig>(&s).ok()),
                    Some(agy_write)
                );
                assert_eq!(
                    serde_json::from_str::<CliProviderConfig>(
                        r#"{"provider":"agy","program":"agy"}"#
                    )
                    .ok(),
                    Some(agy)
                );
                assert_eq!(
                    serde_json::from_str::<CliProviderConfig>(
                        r#"{"provider":"codex","program":"codex"}"#
                    )
                    .ok(),
                    Some(CliProviderConfig::codex())
                );
                assert!(
                    serde_json::from_str::<CliProviderConfig>(
                        r#"{"provider":"agy","program":"agy","extra_field":1}"#
                    )
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains("unknown field"))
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
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains("secret"))
                );
            }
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

                let expected_schema = provider_response_json_schema().to_string();
                let agy_spec = build_command_spec(&agy_cfg, &dash_prompt).expect("agy spec");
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
                        "--print=--leading-dash prompt",
                        "--print-timeout",
                        "2m",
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

                let codex_spec =
                    build_command_spec(&codex_cfg, &structured_prompt).expect("codex spec");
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
                        "-",
                        "--skip-git-repo-check",
                    ]
                );
                assert_eq!(codex_spec.stdin.as_str(), "structured prompt");
                assert_eq!(codex_spec.working_dir, None);

                let minimal_agy =
                    build_command_spec(&CliProviderConfig::agy(), &hi).expect("minimal agy");
                assert!(!minimal_agy.args.iter().any(|arg| arg == "--model"));
                assert_eq!(minimal_agy.args.get(5).map(CommandArg::as_str), Some("--json-schema"));
                assert_eq!(
                    minimal_agy.args.get(6).map(CommandArg::as_str),
                    Some(expected_schema.as_str())
                );
                let minimal_codex =
                    build_command_spec(&CliProviderConfig::codex(), &hi).expect("minimal codex");
                assert!(!minimal_codex.args.iter().any(|arg| arg == "--model"));
                assert!(!minimal_codex.args.iter().any(|arg| arg == "--json-schema"));
            },
        );
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn round_trips_accepted_command_args_and_rejects_nul_prompts_at_construction() {
        let hi = PromptText::from_str("hi").expect("prompt");
        for spec in [
            build_command_spec(&CliProviderConfig::agy(), &hi).expect("agy spec"),
            build_command_spec(&CliProviderConfig::codex(), &hi).expect("codex spec"),
        ] {
            let encoded = serde_json::to_string(&spec.args).expect("encode args");
            let decoded: crate::runner::CommandArgs =
                serde_json::from_str(&encoded).expect("decode args");
            assert_eq!(decoded, spec.args);
        }

        let nul_err = PromptText::try_new("secret\0prompt".to_owned())
            .expect_err("PromptText must reject embedded NUL bytes");
        assert!(nul_err.to_string().contains("NUL byte"), "{nul_err}");
        assert!(!nul_err.to_string().contains("secret"), "{nul_err}");
    }

    #[test]
    fn builds_workspace_write_agy_and_codex_invocations() {
        let checked = PromptText::from_str("hi").ok().map(|hi| {
            let expected_schema = provider_response_json_schema().to_string();
            let agy_write_spec = build_command_spec(
                &CliProviderConfig::agy().with_execution_mode(CliExecutionMode::WorkspaceWrite),
                &hi,
            )
            .expect("agy write spec");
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
            )
            .expect("codex write spec");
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

    /// Nothing of Symbiote's own comes after an extra option that might take it as a value.
    #[test]
    fn extra_arguments_follow_the_whole_command_without_them() {
        let prompt = PromptText::from_str("hi").expect("prompt");
        let extra = ["--note", "-x"].map(|arg| CliArg::from_str(arg).expect("argument"));
        for (provider, prompt_argument, stdin) in
            [(CliProviderKind::Agy, "--print=hi", ""), (CliProviderKind::Codex, "-", "hi")]
        {
            let mut config = CliProviderConfig::new(provider);
            let plain = build_command_spec(&config, &prompt).expect("plain spec");
            config.extra_args = ExtraCliArgs::try_new(extra.to_vec()).expect("extra arguments");

            let spec = build_command_spec(&config, &prompt).expect("extra spec");

            let (own, last) = spec.args.split_at(plain.args.len());
            assert_eq!(own, plain.args.as_slice());
            assert_eq!(own.last().map(CommandArg::as_str), Some(prompt_argument));
            assert_eq!(last, ["--note", "-x"]);
            assert_eq!(spec.stdin.as_str(), stdin);
        }
    }

    #[test]
    fn enforces_agy_argv_boundary_131063_and_131064_while_preserving_codex_131072_stdin() {
        let max_extra = CliArg::from_str("--flag")
            .ok()
            .and_then(|arg| ExtraCliArgs::try_new(vec![arg; MAX_EXTRA_CLI_ARGS]).ok());
        let agy_exact_prompt = PromptText::try_new("x".repeat(MAX_AGY_PRINT_PROMPT_BYTES)).ok();
        let agy_over_prompt = PromptText::try_new("x".repeat(MAX_AGY_PRINT_PROMPT_BYTES + 1)).ok();
        let max_prompt =
            PromptText::try_new("x".repeat(symbiote_provider_contract::MAX_PROMPT_BYTES)).ok();
        let model = ModelName::from_str("gpt-5.4").ok();

        let checked = max_extra
            .zip(agy_exact_prompt)
            .zip(agy_over_prompt)
            .zip(max_prompt)
            .zip(model)
            .map(|((((extra, agy_exact), agy_over), prompt), model)| {
                let mut agy_cfg = CliProviderConfig::agy();
                agy_cfg.model = Some(model.clone());
                agy_cfg.extra_args = extra.clone();

                // 131_063 prompt bytes + "--print=" (8) + NUL (1) == 131_072 == LINUX_MAX_ARG_STRLEN.
                let agy_spec =
                    build_command_spec(&agy_cfg, &agy_exact).expect("131063-byte agy prompt");
                assert_eq!(agy_spec.args.len(), 5 + 2 + 2 + MAX_EXTRA_CLI_ARGS + 1);
                assert_eq!(agy_spec.stdin.as_str(), "");
                let print_arg = agy_spec
                    .args
                    .iter()
                    .find(|arg| arg.as_str().starts_with("--print="))
                    .expect("print arg");
                assert_eq!(print_arg.as_str().len(), MAX_COMMAND_ARG_BYTES);
                assert_eq!(print_arg.as_str().len() + 1, LINUX_MAX_ARG_STRLEN);

                // 131_064 prompt bytes + "--print=" (8) + NUL (1) == 131_073 > LINUX_MAX_ARG_STRLEN.
                let over_err = build_command_spec(&agy_cfg, &agy_over)
                    .expect_err("131064-byte agy prompt must fail closed");
                assert_eq!(
                    over_err,
                    CliCommandSpecError::ArgvPromptTooLarge {
                        provider: CliProviderKind::Agy,
                        actual: 131_064,
                        max: 131_063,
                    }
                );
                assert!(over_err.to_string().contains("131064"), "{over_err}");
                assert!(over_err.to_string().contains("131063"), "{over_err}");
                assert!(over_err.to_string().contains("131072"), "{over_err}");

                // 131_072-byte PromptText is rejected for agy but preserved on stdin for codex.
                assert_eq!(
                    build_command_spec(&agy_cfg, &prompt),
                    Err(CliCommandSpecError::ArgvPromptTooLarge {
                        provider: CliProviderKind::Agy,
                        actual: 131_072,
                        max: 131_063,
                    })
                );

                // Oversized inline JSON schema also fails closed in build_agy_args.
                let huge_schema = serde_json::Value::String("s".repeat(MAX_COMMAND_ARG_BYTES + 1));
                let schema_err = build_agy_args(&agy_cfg, &agy_exact, &huge_schema)
                    .expect_err("oversized schema must fail closed");
                assert_eq!(
                    schema_err,
                    CliCommandSpecError::JsonSchemaArgTooLarge {
                        provider: CliProviderKind::Agy,
                        actual: huge_schema.to_string().len(),
                    }
                );
                assert!(schema_err.to_string().contains("131071"), "{schema_err}");

                let mut codex_cfg = CliProviderConfig::codex();
                codex_cfg.model = Some(model);
                codex_cfg.extra_args = extra;
                let codex_spec = build_command_spec(&codex_cfg, &prompt)
                    .expect("131072-byte codex stdin prompt");
                assert_eq!(codex_spec.args.len(), 7 + 2 + MAX_EXTRA_CLI_ARGS + 1);
                assert_eq!(
                    codex_spec.stdin.as_str().len(),
                    symbiote_provider_contract::MAX_PROMPT_BYTES
                );

                let schema_path_res = OutputSchemaPath::from_str("/tmp/symbiote-schema.json");
                assert!(schema_path_res.is_ok());
                if let Ok(schema_path) = schema_path_res {
                    let codex_with_schema = build_command_spec_with_output_schema(
                        &codex_cfg,
                        &prompt,
                        Some(&schema_path),
                    )
                    .expect("codex with schema");
                    assert_eq!(codex_with_schema.args.len(), 7 + 2 + 2 + MAX_EXTRA_CLI_ARGS + 1);
                    assert_eq!(
                        codex_with_schema.args.get(7).map(CommandArg::as_str),
                        Some("--output-schema")
                    );
                    assert_eq!(
                        codex_with_schema.args.get(8).map(CommandArg::as_str),
                        Some("/tmp/symbiote-schema.json")
                    );
                    // Agy continues using inline --json-schema regardless of output_schema_path.
                    let agy_with_schema = build_command_spec_with_output_schema(
                        &agy_cfg,
                        &agy_exact,
                        Some(&schema_path),
                    )
                    .expect("agy exact with schema");
                    assert_eq!(agy_with_schema, agy_spec);
                }
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_agy_argv_boundary_in_utf8_bytes_not_char_count() {
        let agy_cfg = CliProviderConfig::agy();

        // Identical char count (65_532 chars) across both sides of the byte boundary:
        // 65_531 * 'é' (2B) + 'a' (1B) = 131_063 bytes -> accepted,
        // 65_532 * 'é' (2B) = 131_064 bytes -> rejected.
        let mut utf8_exact_raw = "é".repeat(65_531);
        utf8_exact_raw.push('a');
        assert_eq!((utf8_exact_raw.chars().count(), utf8_exact_raw.len()), (65_532, 131_063));
        let utf8_exact = PromptText::try_new(utf8_exact_raw).expect("utf8 131063");
        let utf8_spec = build_command_spec(&agy_cfg, &utf8_exact).expect("utf8 131063 agy ok");
        assert_eq!(
            utf8_spec
                .args
                .iter()
                .find(|arg| arg.as_str().starts_with("--print="))
                .map(|arg| arg.as_str().len()),
            Some(MAX_COMMAND_ARG_BYTES)
        );

        let utf8_over_raw = "é".repeat(65_532);
        assert_eq!((utf8_over_raw.chars().count(), utf8_over_raw.len()), (65_532, 131_064));
        let utf8_over = PromptText::try_new(utf8_over_raw).expect("utf8 131064");
        assert_eq!(
            build_command_spec(&agy_cfg, &utf8_over),
            Err(CliCommandSpecError::ArgvPromptTooLarge {
                provider: CliProviderKind::Agy,
                actual: 131_064,
                max: 131_063,
            })
        );
    }
}

mod build_command_spec_with_output_schema {
    use super::*;

    #[test]
    fn constructs_complete_argv_stdin_and_working_dir_for_both_providers_with_and_without_schema() {
        let prompt = PromptText::from_str("Execute step 1").expect("prompt");
        let model = ModelName::from_str("gpt-5.4").expect("model");
        let working_dir = WorkingDir::try_new("/tmp/symbiote-work".to_owned()).expect("dir");
        let custom_agy = ProgramName::from_str("/opt/custom/agy-bin").expect("agy bin");
        let custom_codex = ProgramName::from_str("/opt/custom/codex-bin").expect("codex bin");
        let expected_max_extras: usize = 64;
        assert_eq!(MAX_EXTRA_CLI_ARGS, expected_max_extras);
        let extra_raw: Vec<String> =
            (0..expected_max_extras).map(|idx| format!("--extra-{idx}")).collect();
        let extra = ExtraCliArgs::try_new(
            extra_raw.iter().map(|raw| CliArg::from_str(raw).expect("arg")).collect(),
        )
        .expect("64 extras");
        let schema_path = OutputSchemaPath::from_str("/tmp/codex-schema.json").expect("schema");
        let expected_schema = provider_response_json_schema().to_string();

        for (mode, expected_mode_arg) in
            [(CliExecutionMode::ReadOnly, "plan"), (CliExecutionMode::WorkspaceWrite, "auto")]
        {
            let mut agy_cfg = CliProviderConfig::agy().with_execution_mode(mode);
            agy_cfg.program = custom_agy.clone();
            agy_cfg.model = Some(model.clone());
            agy_cfg.working_dir = Some(working_dir.clone());
            agy_cfg.extra_args = extra.clone();

            let mut expected_agy = vec![
                "--sandbox".to_owned(),
                "--output-format".to_owned(),
                "json".to_owned(),
                "--mode".to_owned(),
                expected_mode_arg.to_owned(),
                "--json-schema".to_owned(),
                expected_schema.clone(),
                "--model".to_owned(),
                "gpt-5.4".to_owned(),
                "--print=Execute step 1".to_owned(),
            ];
            expected_agy.extend(extra_raw.iter().cloned());

            for schema_opt in [None, Some(&schema_path)] {
                let spec = build_command_spec_with_output_schema(&agy_cfg, &prompt, schema_opt)
                    .expect("agy spec");
                assert_eq!(spec.program, custom_agy);
                assert_eq!(spec.args.as_slice(), expected_agy.as_slice());
                assert_eq!(spec.stdin.as_str(), "");
                assert_eq!(spec.working_dir.as_ref(), Some(&working_dir));
            }
        }

        for (mode, expected_sandbox) in [
            (CliExecutionMode::ReadOnly, "read-only"),
            (CliExecutionMode::WorkspaceWrite, "workspace-write"),
        ] {
            let mut codex_cfg = CliProviderConfig::codex().with_execution_mode(mode);
            codex_cfg.program = custom_codex.clone();
            codex_cfg.model = Some(model.clone());
            codex_cfg.working_dir = Some(working_dir.clone());
            codex_cfg.extra_args = extra.clone();

            let mut expected_without = vec![
                "exec".to_owned(),
                "--json".to_owned(),
                "--ephemeral".to_owned(),
                "--sandbox".to_owned(),
                expected_sandbox.to_owned(),
                "--color".to_owned(),
                "never".to_owned(),
                "--model".to_owned(),
                "gpt-5.4".to_owned(),
                "-".to_owned(),
            ];
            expected_without.extend(extra_raw.iter().cloned());

            let codex_without = build_command_spec_with_output_schema(&codex_cfg, &prompt, None)
                .expect("codex without schema");
            assert_eq!(codex_without.program, custom_codex);
            assert_eq!(codex_without.args.as_slice(), expected_without.as_slice());
            assert_eq!(codex_without.stdin.as_str(), "Execute step 1");
            assert_eq!(codex_without.working_dir.as_ref(), Some(&working_dir));

            let mut expected_with = vec![
                "exec".to_owned(),
                "--json".to_owned(),
                "--ephemeral".to_owned(),
                "--sandbox".to_owned(),
                expected_sandbox.to_owned(),
                "--color".to_owned(),
                "never".to_owned(),
                "--output-schema".to_owned(),
                "/tmp/codex-schema.json".to_owned(),
                "--model".to_owned(),
                "gpt-5.4".to_owned(),
                "-".to_owned(),
            ];
            expected_with.extend(extra_raw.iter().cloned());

            let codex_with =
                build_command_spec_with_output_schema(&codex_cfg, &prompt, Some(&schema_path))
                    .expect("codex with schema");
            assert_eq!(codex_with.program, custom_codex);
            assert_eq!(codex_with.args.as_slice(), expected_with.as_slice());
            assert_eq!(codex_with.stdin.as_str(), "Execute step 1");
            assert_eq!(codex_with.working_dir.as_ref(), Some(&working_dir));
        }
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

    /// `agy` 1.6.3 answers like this when the model wanted to run a command and nobody could allow
    /// it. The reason must not be that text is missing.
    ///
    /// Known flaw: `T-BUG-DENIED-ACTION-LOOKS-LIKE-NO-ANSWER`. Remove `should_panic` with the fix.
    #[test]
    #[should_panic(expected = "the error does not say that an action was denied")]
    fn says_that_agy_denied_an_action() {
        let receipt = r#"{"status":"SUCCESS","response":"","num_turns":1,"denied_actions":[{"action":"command","display_name":"Bash"}]}"#;
        let error = extract_cli_assistant_text(CliProviderKind::Agy, receipt)
            .map_err(|error| error.to_string());
        assert!(
            error.as_ref().is_err_and(|text| text.contains("denied")),
            "the error does not say that an action was denied: {error:?}"
        );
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

    #[test]
    fn covers_provider_serde_errors_and_gateway_negative_branches() {
        assert!(serde_json::from_str::<CliArg>("123").is_err());
        assert!(serde_json::from_str::<ExtraCliArgs>("123").is_err());
        assert!(serde_json::from_str::<CliProviderKind>("123").is_err());
        assert!(serde_json::from_str::<CliExecutionMode>("123").is_err());

        // Direct provider object missing context_delta -> unrecognized receipt.
        assert!(matches!(
            extract_cli_assistant_text(CliProviderKind::Agy, r#"{"outcome":1}"#),
            Err(CliGatewayError::MalformedProviderOutput(_))
        ));
        // Agy receipt with null structured_output falls through to response.
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Agy,
                r#"{"status":"SUCCESS","structured_output":null,"response":"fallback-text"}"#,
            ),
            Ok("fallback-text".to_owned())
        );
        // Agy receipt with non-string response fails with MissingAssistantText.
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Agy,
                r#"{"status":"SUCCESS","response":123}"#,
            ),
            Err(CliGatewayError::MissingAssistantText)
        );
        // Codex item.completed with non-object item and agent_message with non-string text are ignored.
        assert_eq!(
            extract_cli_assistant_text(
                CliProviderKind::Codex,
                "{\"type\":\"item.completed\",\"item\":123}\n{\"type\":\"agent_message\",\"text\":456}\n{\"type\":\"turn.completed\"}"
            ),
            Err(CliGatewayError::MissingAssistantText)
        );
    }

    #[test]
    fn configures_liveness_policy_and_shared_build_cache() {
        use crate::env_policy::SharedBuildCacheMode;
        use crate::runner::{CliTimeoutSecs, LivenessTimeoutSecs, WorkingDir};

        let dir = WorkingDir::try_new("/tmp/warm-target".to_owned()).ok();
        let mode = dir.map_or(SharedBuildCacheMode::Sccache, SharedBuildCacheMode::SharedTargetDir);
        let cfg = CliProviderConfig::codex()
            .with_timeout_secs(CliTimeoutSecs::const_new::<60>())
            .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<15>()))
            .with_build_cache(mode.clone());
        assert_eq!(cfg.liveness_policy().hard_timeout(), CliTimeoutSecs::const_new::<60>());
        assert_eq!(
            cfg.liveness_policy().liveness_timeout(),
            Some(LivenessTimeoutSecs::const_new::<15>())
        );
        assert_eq!(cfg.build_cache(), &mode);
        let encoded = serde_json::to_string(&cfg).ok();
        assert_eq!(
            encoded.as_deref().and_then(|j| serde_json::from_str::<CliProviderConfig>(j).ok()),
            Some(cfg)
        );
    }
}
