mod command_char {
    mod as_char {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CliArg, CommandArg};

        proptest! {
            #[test]
            fn returns_exact_scalar_matching_source_text(text in "[a-z0-9_-]{1,16}") {
                if let Ok(cli_arg) = CliArg::try_new(text.clone()) {
                    let domain_arg = CommandArg::from_domain(&cli_arg);
                    let first = domain_arg.chars().next();
                    let text_first = text.chars().next();
                    prop_assert_eq!(
                        first.map(symbiote_adapter_cli::CommandChar::as_char),
                        text_first
                    );
                }
            }
        }
    }

    mod to_ascii_uppercase {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CliArg, CommandArg};

        proptest! {
            #[test]
            fn uppercases_every_ascii_character_without_mutating_source(
                text in "[a-z0-9_-]{1,16}",
            ) {
                if let Ok(cli_arg) = CliArg::try_new(text.clone()) {
                    let domain_arg = CommandArg::from_domain(&cli_arg);
                    let actual: String = domain_arg
                        .chars()
                        .map(|ch| ch.to_ascii_uppercase().as_char())
                        .collect();
                    prop_assert_eq!(actual, text.to_ascii_uppercase());
                }
            }
        }
    }
}

mod command_arg {
    mod try_new {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn accepts_valid_text_and_rejects_nul_without_leaking_text(
                text in "[a-z0-9_-]{1,16}",
            ) {
                let ok_arg = CommandArg::try_new(text.clone());
                prop_assert_eq!(ok_arg.as_ref().map(CommandArg::as_str), Ok(text.as_str()));
                let err = CommandArg::try_new(format!("sekrit-{text}\0"));
                prop_assert!(err.is_err());
                if let Err(err) = err {
                    let msg = err.to_string();
                    prop_assert!(msg.contains("NUL byte"), "{msg}");
                    prop_assert!(!msg.contains("sekrit"), "{msg}");
                }
            }
        }
    }

    mod from_static {
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn builds_exact_static_arg_across_checked_literals(idx in 0usize..4) {
                let arg = match idx {
                    0 => static_command_arg!(""),
                    1 => static_command_arg!("-q"),
                    2 => static_command_arg!("--flag=value"),
                    _ => static_command_arg!("arg with spaces"),
                };
                let expected = ["", "-q", "--flag=value", "arg with spaces"][idx];
                prop_assert_eq!(arg.as_str(), expected);
                prop_assert!(!arg.as_str().contains('\0'));
            }
        }
    }

    mod from_domain {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CliArg, CommandArg};

        proptest! {
            #[test]
            fn preserves_validated_domain_string_verbatim(text in "[a-z0-9_-]{1,16}") {
                if let Ok(cli_arg) = CliArg::try_new(text.clone()) {
                    let domain_arg = CommandArg::from_domain(&cli_arg);
                    prop_assert_eq!(domain_arg.as_str(), text.as_str());
                }
            }
        }
    }

    mod from_json {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn matches_json_serialization_without_raw_nul(text in "[a-z0-9_-]{1,16}") {
                let json_val = serde_json::json!({"v": format!("{text}\0")});
                let json_arg = CommandArg::from_json(&json_val);
                prop_assert_eq!(json_arg.as_str(), json_val.to_string());
                prop_assert!(!json_arg.as_str().contains('\0'));
            }
        }
    }

    mod concat {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CliArg, CommandArg};

        proptest! {
            #[test]
            fn concatenates_validated_arguments_in_exact_order(
                left in "[a-z0-9_-]{1,16}",
                right in "[a-z0-9_-]{1,16}",
            ) {
                let empty = CommandArg::concat([]);
                prop_assert_eq!(empty.as_str(), "");
                if let (Ok(left_cli), Ok(right_cli)) =
                    (CliArg::try_new(left.clone()), CliArg::try_new(right.clone()))
                {
                    let combined = CommandArg::concat([
                        CommandArg::from_domain(&left_cli),
                        static_command_arg!(":"),
                        CommandArg::from_domain(&right_cli),
                    ]);
                    prop_assert_eq!(combined.as_str(), format!("{left}:{right}"));
                }
            }
        }
    }

    mod chars {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, CommandChar};

        proptest! {
            #[test]
            fn yields_exact_sequence_of_non_nul_characters(text in "[a-z0-9_-]{0,16}") {
                let arg = CommandArg::try_new(text.clone());
                prop_assert!(arg.is_ok(), "{arg:?}");
                if let Ok(arg) = arg {
                    let chars: Vec<char> = arg.chars().map(CommandChar::as_char).collect();
                    let expected: Vec<char> = text.chars().collect();
                    prop_assert_eq!(chars, expected);
                }
            }
        }
    }

    mod push_char {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn appends_validated_characters_in_order(
                base in "[a-z0-9_-]{0,12}",
                extra in "[a-z0-9_-]{1,8}",
            ) {
                let base_arg = CommandArg::try_new(base.clone());
                let extra_arg = CommandArg::try_new(extra.clone());
                prop_assert!(base_arg.is_ok() && extra_arg.is_ok());
                if let (Ok(mut built), Ok(extra_arg)) = (base_arg, extra_arg) {
                    for ch in extra_arg.chars() {
                        built.push_char(ch);
                    }
                    prop_assert_eq!(built.as_str(), format!("{base}{extra}"));
                }
            }
        }
    }

    mod pop {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn pops_characters_in_reverse_order_until_empty(text in "[a-z0-9_-]{0,16}") {
                let arg = CommandArg::try_new(text.clone());
                prop_assert!(arg.is_ok(), "{arg:?}");
                if let Ok(mut arg) = arg {
                    let mut popped = Vec::new();
                    while let Some(ch) = arg.pop() {
                        popped.push(ch.as_char());
                    }
                    let expected: Vec<char> = text.chars().rev().collect();
                    prop_assert_eq!(popped, expected);
                    prop_assert_eq!(arg.pop(), None);
                    prop_assert_eq!(arg.as_str(), "");
                }
            }
        }
    }

    mod as_str {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn borrows_exact_validated_string_slice(text in "[a-z0-9_-]{0,16}") {
                let arg = CommandArg::try_new(text.clone());
                prop_assert!(arg.is_ok(), "{arg:?}");
                if let Ok(arg) = arg {
                    prop_assert_eq!(arg.as_str(), text.as_str());
                }
            }
        }
    }

    mod into_inner {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn returns_exact_owned_string(text in "[a-z0-9_-]{0,16}") {
                let arg = CommandArg::try_new(text.clone());
                prop_assert!(arg.is_ok(), "{arg:?}");
                if let Ok(arg) = arg {
                    prop_assert_eq!(arg.into_inner(), text);
                }
            }
        }
    }

    mod from {
        mod u32 {
            use proptest::prelude::*;
            use symbiote_adapter_cli::CommandArg;

            proptest! {
                #[test]
                fn formats_any_u32_in_decimal(value in any::<u32>()) {
                    let arg = CommandArg::from(value);
                    prop_assert_eq!(arg.as_str(), value.to_string());
                    prop_assert!(!arg.as_str().contains('\0'));
                }
            }
        }

        mod u64 {
            use proptest::prelude::*;
            use symbiote_adapter_cli::CommandArg;

            proptest! {
                #[test]
                fn formats_any_u64_in_decimal(value in any::<u64>()) {
                    let arg = CommandArg::from(value);
                    prop_assert_eq!(arg.as_str(), value.to_string());
                    prop_assert!(!arg.as_str().contains('\0'));
                }
            }
        }
    }
}

mod command_args {
    mod try_new {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArgs, MAX_COMMAND_ARGS};

        proptest! {
            #[test]
            fn rejects_nul_bytes_in_any_argument_without_leaking_text(
                before in prop::collection::vec("[a-z0-9_-]{1,8}", 0..4),
                prefix in "[a-z0-9_-]{0,8}",
                suffix in "[a-z0-9_-]{0,8}",
            ) {
                let valid = CommandArgs::try_new(before.clone());
                prop_assert_eq!(valid.as_ref().map(CommandArgs::as_slice), Ok(before.as_slice()));

                let mut args = before;
                let bad_index = args.len() + 1;
                let secret = format!("sekrit-{prefix}\0{suffix}");
                args.push(secret);

                let err = CommandArgs::try_new(args);
                prop_assert!(err.is_err());
                if let Err(err) = err {
                    let msg = err.to_string();
                    prop_assert!(msg.contains(&format!("command argument {bad_index}")), "{msg}");
                    prop_assert!(!msg.contains("sekrit"), "{msg}");
                }
                prop_assert!(CommandArgs::try_new(vec!["x".to_owned(); MAX_COMMAND_ARGS + 1]).is_err());
            }
        }
    }

    mod from_array {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArgs;

        proptest! {
            #[test]
            fn preserves_valid_elements_and_rejects_nul_without_leaking_text(
                a in "[a-z0-9_-]{1,16}",
                b in "[a-z0-9_-]{1,16}",
            ) {
                let args = CommandArgs::from_array([a.clone(), b.clone()]);
                prop_assert_eq!(args.as_ref().map(CommandArgs::as_slice), Ok(&[a.clone(), b.clone()][..]));

                let bad = CommandArgs::from_array([a, format!("sekrit-{b}\0tail")]);
                prop_assert!(bad.is_err());
                if let Err(err) = bad {
                    let msg = err.to_string();
                    prop_assert!(msg.contains("command argument 2"), "{msg}");
                    prop_assert!(!msg.contains("sekrit"), "{msg}");
                }
            }
        }
    }

    mod from_validated_array {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CliArg, CommandArg, CommandArgs};

        proptest! {
            #[test]
            fn builds_nul_free_command_args_across_all_constructors(
                text in "[a-z0-9_-]{1,16}",
                n32 in any::<u32>(),
                n64 in any::<u64>(),
            ) {
                if let Ok(cli_arg) = CliArg::try_new(text.clone()) {
                    let domain_arg = CommandArg::from_domain(&cli_arg);
                    let json_val = serde_json::json!({"v": format!("{text}\0")});
                    let json_arg = CommandArg::from_json(&json_val);
                    let built = CommandArg::concat([static_command_arg!("p-"), domain_arg.clone()]);

                    let args = CommandArgs::from_validated_array([
                        static_command_arg!("--flag"),
                        CommandArg::from(n32),
                        CommandArg::from(n64),
                        domain_arg,
                        json_arg,
                        built,
                    ]);
                    prop_assert_eq!(args.len(), 6);
                    prop_assert_eq!(args[0].as_str(), "--flag");
                    prop_assert_eq!(&args[1], &n32.to_string());
                    prop_assert_eq!(&args[2], &n64.to_string());
                    prop_assert_eq!(args[3].as_str(), text.as_str());
                    prop_assert_eq!(args[4].as_str(), json_val.to_string());
                    prop_assert_eq!(&args[5], &format!("p-{text}"));
                }
            }
        }
    }

    mod from_provider_parts {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            CliArg, CliProviderConfig, CommandArgs, ExtraCliArgs, ModelName, OutputSchemaPath,
            PromptText, build_command_spec_with_output_schema,
        };

        proptest! {
            #[test]
            fn places_schema_model_prompt_and_extra_args_in_exact_order(
                prompt_raw in "[a-z0-9_-]{1,16}",
                model_raw in prop::option::of("[a-z0-9.-]{1,12}"),
                include_schema in any::<bool>(),
                include_extra in any::<bool>(),
            ) {
                if let Ok(prompt) = PromptText::try_new(prompt_raw.clone()) {
                    let schema = include_schema
                        .then(|| OutputSchemaPath::try_new("/tmp/s.json".to_owned()).ok())
                        .flatten();
                    let extra = if include_extra {
                        CliArg::try_new("--verbose".to_owned())
                            .ok()
                            .and_then(|a| ExtraCliArgs::try_new(vec![a]).ok())
                            .unwrap_or_else(ExtraCliArgs::empty)
                    } else {
                        ExtraCliArgs::empty()
                    };
                    let mut cfg = CliProviderConfig::codex();
                    cfg.model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                    cfg.extra_args = extra;

                    let spec = build_command_spec_with_output_schema(&cfg, &prompt, schema.as_ref());
                    prop_assert!(spec.is_ok());
                    if let Ok(spec) = spec {
                        let mut expected = vec![
                            "exec".to_owned(),
                            "--json".to_owned(),
                            "--ephemeral".to_owned(),
                            "--sandbox".to_owned(),
                            "read-only".to_owned(),
                            "--color".to_owned(),
                            "never".to_owned(),
                        ];
                        if let Some(path) = schema.as_ref() {
                            expected.push("--output-schema".to_owned());
                            expected.push(path.as_str().to_owned());
                        }
                        if let Some(model) = cfg.model.as_ref() {
                            expected.push("--model".to_owned());
                            expected.push(model.as_str().to_owned());
                        }
                        expected.push("-".to_owned());
                        expected.extend(cfg.extra_args.iter().map(|a| a.as_str().to_owned()));
                        prop_assert_eq!(spec.args.as_slice(), expected.as_slice());

                        let encoded = serde_json::to_string(&spec.args).ok();
                        let decoded = encoded
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<CommandArgs>(raw).ok());
                        prop_assert_eq!(decoded, Some(spec.args));
                    }

                    if let Ok(nul_prompt) = PromptText::try_new(format!("sekrit-{prompt_raw}\0tail")) {
                        let agy_err = build_command_spec_with_output_schema(
                            &CliProviderConfig::agy(),
                            &nul_prompt,
                            None,
                        );
                        prop_assert!(agy_err.is_err());
                        if let Err(err) = agy_err {
                            let msg = err.to_string();
                            prop_assert!(msg.contains("command argument 8"), "{msg}");
                            prop_assert!(!msg.contains("sekrit"), "{msg}");
                        }
                    }
                }
            }
        }
    }

    mod serde {
        mod deserialize {
            use proptest::prelude::*;
            use symbiote_adapter_cli::CommandArgs;

            proptest! {
                #[test]
                fn round_trips_valid_args_and_rejects_nul_bytes(
                    before in prop::collection::vec("[a-z0-9_-]{1,8}", 0..4),
                    prefix in "[a-z0-9_-]{0,8}",
                    suffix in "[a-z0-9_-]{0,8}",
                ) {
                    let ok_json = serde_json::to_string(&before).ok();
                    let decoded = ok_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<CommandArgs>(raw).ok());
                    prop_assert_eq!(
                        decoded.as_ref().map(CommandArgs::as_slice),
                        Some(before.as_slice())
                    );

                    let mut bad_args = before;
                    let bad_index = bad_args.len() + 1;
                    bad_args.push(format!("sekrit-{prefix}\0{suffix}"));
                    let bad_json = serde_json::to_string(&bad_args).ok();
                    let bad_err = bad_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<CommandArgs>(raw).err());
                    prop_assert!(bad_err.is_some());
                    if let Some(err) = bad_err {
                        let msg = err.to_string();
                        prop_assert!(
                            msg.contains(&format!("command argument {bad_index}")),
                            "{msg}"
                        );
                        prop_assert!(!msg.contains("sekrit"), "{msg}");
                    }
                    prop_assert!(serde_json::from_str::<CommandArgs>("123").is_err());
                }
            }
        }
    }
}

mod non_zero_exit_code {
    mod const_new {
        use proptest::prelude::*;
        use symbiote_adapter_cli::NonZeroExitCode;

        proptest! {
            #[test]
            fn returns_exact_const_exit_code_across_boundaries(idx in 0usize..3) {
                let actual = match idx {
                    0 => NonZeroExitCode::const_new::<1>().as_u8(),
                    1 => NonZeroExitCode::const_new::<42>().as_u8(),
                    _ => NonZeroExitCode::const_new::<255>().as_u8(),
                };
                let expected = [1u8, 42u8, 255u8][idx];
                prop_assert_eq!(actual, expected);
            }
        }
    }
}
