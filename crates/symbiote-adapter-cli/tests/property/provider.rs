use proptest::prelude::*;

use super::{
    CliExecutionMode, CliProviderConfig, CliProviderKind, ModelName, PromptText,
    build_command_spec, extract_cli_assistant_text,
};

mod prompt_text {
    use super::*;

    mod into_command_stdin {
        use super::*;

        proptest! {
            #[test]
            fn preserves_all_valid_prompt_bytes_infallibly(raw in "[^\\x00]{1,128}") {
                if let Ok(prompt) = PromptText::try_new(raw.clone()) {
                    let stdin = prompt.into_command_stdin();
                    prop_assert_eq!(stdin.as_str(), raw.as_str());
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
                let expected_schema = crate::envelope::provider_response_json_schema().to_string();
                let agy_spec = build_command_spec(&agy_cfg, &prompt);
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
                    agy_spec.args.last().map(String::as_str),
                    Some(expected_flag.as_str())
                );

                let mut codex_cfg = CliProviderConfig::codex().with_execution_mode(mode);
                codex_cfg.model = model;
                let codex_spec = build_command_spec(&codex_cfg, &prompt);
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
                prop_assert_eq!(codex_spec.args.last().map(String::as_str), Some("-"));
            }
        }
    }
}

mod extract_cli_assistant_text {
    use super::*;

    proptest! {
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
}

mod cli_provider_config {
    use super::*;
    use crate::env_policy::{ChildEnvPolicy, SecretEnvVarName};

    proptest! {
        #[test]
        fn default_configs_forbid_secrets_and_round_trip_explicit_opt_in_json(
            provider_idx in 0usize..2,
            secret_idx in 0u8..8,
            canary in "[a-zA-Z0-9]{16,32}",
        ) {
            let kind = CliProviderKind::members()[provider_idx];
            let base = CliProviderConfig::new(kind);
            prop_assert!(!base.env_policy.allows_any_secret());
            prop_assert_eq!(base.env_policy.clone(), kind.default_env_policy());

            let secret_key = format!("PROVIDER_{secret_idx:02}_API_KEY");
            if let Ok(sec) = SecretEnvVarName::try_new(secret_key)
                && let Ok(cfg) = base.try_with_secret_env_var(sec)
            {
                let dbg = format!("{cfg:?}");
                let json = serde_json::to_string(&cfg).ok();
                prop_assert!(!dbg.contains(&canary));
                if let Some(ref encoded) = json {
                    prop_assert!(!encoded.contains(&canary));
                    prop_assert_eq!(
                        serde_json::from_str::<CliProviderConfig>(encoded).ok(),
                        Some(cfg.clone())
                    );
                }
                let minimal = cfg.with_env_policy(ChildEnvPolicy::minimal());
                prop_assert!(!minimal.env_policy.allows_any_secret());
            }
        }
    }
}
