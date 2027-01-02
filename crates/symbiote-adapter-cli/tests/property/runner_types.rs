mod command_char {
    mod const_new {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandChar;

        proptest! {
            #[test]
            fn builds_non_nul_command_chars_at_compile_time(idx in 0usize..3) {
                let (ch, expected) = match idx {
                    0 => (CommandChar::const_new::<'-'>(), '-'),
                    1 => (CommandChar::const_new::<'z'>(), 'z'),
                    _ => (CommandChar::const_new::<'é'>(), 'é'),
                };
                prop_assert_eq!(ch.as_char(), expected);
            }
        }
    }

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
        use symbiote_adapter_cli::{CliArg, CommandArg, CommandChar};

        proptest! {
            #[test]
            fn uppercases_every_ascii_character_without_mutating_source(
                text in "[a-z0-9_~-]{1,16}",
            ) {
                if let Ok(cli_arg) = CliArg::try_new(text.clone()) {
                    let domain_arg = CommandArg::from_domain(&cli_arg);
                    let actual: String = domain_arg
                        .chars()
                        .map(|ch| ch.to_ascii_uppercase().as_char())
                        .collect();
                    prop_assert_eq!(actual, text.to_ascii_uppercase());
                }
                prop_assert_eq!(CommandChar::const_new::<'a'>().to_ascii_uppercase().as_char(), 'A');
                prop_assert_eq!(CommandChar::const_new::<'z'>().to_ascii_uppercase().as_char(), 'Z');
                prop_assert_eq!(CommandChar::const_new::<'-'>().to_ascii_uppercase().as_char(), '-');
                prop_assert_eq!(CommandChar::const_new::<'~'>().to_ascii_uppercase().as_char(), '~');
                prop_assert_eq!(CommandChar::const_new::<'é'>().to_ascii_uppercase().as_char(), 'é');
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

    mod try_from_prompt {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            CommandArg, MAX_COMMAND_ARG_BYTES, MAX_PROMPT_BYTES, PromptText,
        };

        proptest! {
            #[test]
            fn accepts_up_to_131071_and_rejects_131072_prompt(ch in "[a-z0-9]") {
                let Ok(exact_prompt) = PromptText::try_new(ch.repeat(MAX_COMMAND_ARG_BYTES)) else {
                    return Err(TestCaseError::fail("131071 prompt"));
                };
                prop_assert_eq!(
                    CommandArg::try_from_prompt(&exact_prompt).map(|a| a.as_str().len()),
                    Ok(MAX_COMMAND_ARG_BYTES)
                );
                let Ok(max_prompt) = PromptText::try_new(ch.repeat(MAX_PROMPT_BYTES)) else {
                    return Err(TestCaseError::fail("131072 prompt"));
                };
                prop_assert!(CommandArg::try_from_prompt(&max_prompt).is_err());
            }
        }
    }

    mod try_from_json {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES};

        proptest! {
            #[test]
            fn serializes_bounded_json_and_rejects_oversized_payload(text in "[a-z0-9_-]{1,16}") {
                let json_ok = serde_json::json!({"v": text});
                prop_assert_eq!(
                    CommandArg::try_from_json(&json_ok).map(|a| a.as_str().to_owned()),
                    Ok(json_ok.to_string())
                );
                let json_over = serde_json::Value::String("q".repeat(MAX_COMMAND_ARG_BYTES));
                prop_assert!(CommandArg::try_from_json(&json_over).is_err());
            }
        }
    }

    mod try_concat_slice {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES};

        proptest! {
            #[test]
            fn concatenates_slice_within_limit_and_reports_complete_overflow_total(
                extra_a in 1usize..=4,
                extra_b in 1usize..=4,
            ) {
                let pair = [static_command_arg!("k"), static_command_arg!("v")];
                prop_assert_eq!(
                    CommandArg::try_concat_slice(&pair).map(|a| a.as_str().to_owned()),
                    Ok("kv".to_owned())
                );
                let Ok(full) = CommandArg::try_new("x".repeat(MAX_COMMAND_ARG_BYTES)) else {
                    return Err(TestCaseError::fail("full arg"));
                };
                let Ok(p1) = CommandArg::try_new("a".repeat(extra_a)) else {
                    return Err(TestCaseError::fail("p1"));
                };
                let Ok(p2) = CommandArg::try_new("b".repeat(extra_b)) else {
                    return Err(TestCaseError::fail("p2"));
                };
                let expected_total = MAX_COMMAND_ARG_BYTES + extra_a + extra_b;
                let parts = [full, p1, p2];
                let err = CommandArg::try_concat_slice(&parts);
                prop_assert!(
                    err.as_ref().is_err_and(|e| e.to_string().contains(&expected_total.to_string())),
                    "{err:?}"
                );
            }
        }
    }

    mod try_concat {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES};

        proptest! {
            #[test]
            fn concatenates_array_within_limit_and_reports_complete_overflow_total(
                extra_a in 1usize..=4,
                extra_b in 1usize..=4,
            ) {
                prop_assert_eq!(
                    CommandArg::try_concat([static_command_arg!("k"), static_command_arg!("v")])
                        .map(|a| a.as_str().to_owned()),
                    Ok("kv".to_owned())
                );
                let Ok(full) = CommandArg::try_new("x".repeat(MAX_COMMAND_ARG_BYTES)) else {
                    return Err(TestCaseError::fail("full arg"));
                };
                let Ok(p1) = CommandArg::try_new("a".repeat(extra_a)) else {
                    return Err(TestCaseError::fail("p1"));
                };
                let Ok(p2) = CommandArg::try_new("b".repeat(extra_b)) else {
                    return Err(TestCaseError::fail("p2"));
                };
                let expected_total = MAX_COMMAND_ARG_BYTES + extra_a + extra_b;
                let err = CommandArg::try_concat([full, p1, p2]);
                prop_assert!(
                    err.as_ref().is_err_and(|e| e.to_string().contains(&expected_total.to_string())),
                    "{err:?}"
                );
            }
        }
    }

    mod try_push_char {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, CommandChar, MAX_COMMAND_ARG_BYTES};

        proptest! {
            #[test]
            fn appends_within_limit_and_leaves_self_unchanged_on_overflow(ch in "[a-z]") {
                let Ok(mut near) = CommandArg::try_new(ch.repeat(MAX_COMMAND_ARG_BYTES - 1)) else {
                    return Err(TestCaseError::fail("near arg"));
                };
                prop_assert!(near.try_push_char(CommandChar::const_new::<'z'>()).is_ok());
                let before = near.as_str().to_owned();
                prop_assert!(near.try_push_char(CommandChar::const_new::<'é'>()).is_err());
                prop_assert_eq!(near.as_str(), before.as_str());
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

    mod concat_short {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            CliArg, CommandArg, CommandChar, MAX_SHORT_COMMAND_ARG_BYTES, OutputSchemaPath,
            ShortCommandArg,
        };

        proptest! {
            #[test]
            fn concatenates_short_fragments_and_matches_json_quoting_for_paths(
                left in "[a-z0-9_-]{1,16}",
                raw_path in "[a-zA-Z0-9é\"\\\\/_-]{1,24}",
                n32 in any::<u32>(),
                n64 in any::<u64>(),
                cap in 0usize..8,
            ) {
                let empty_short = CommandArg::concat_short([]);
                prop_assert_eq!(empty_short.as_str(), "");
                if let (Ok(cli_arg), Ok(path)) =
                    (CliArg::try_new(left.clone()), OutputSchemaPath::try_new(raw_path))
                {
                    let domain_short = ShortCommandArg::from_domain(&cli_arg);
                    let path_short = ShortCommandArg::from(&path);
                    prop_assert_eq!(path_short.as_str(), path.as_str());
                    let widened = CommandArg::from(domain_short.clone());
                    prop_assert_eq!(widened.as_str(), left.as_str());

                    let json_short = ShortCommandArg::from_json_quoted_path_text(&path);
                    let expected_json =
                        serde_json::Value::String(path.as_str().to_owned()).to_string();
                    prop_assert_eq!(json_short.as_str(), expected_json.as_str());

                    let combined = CommandArg::concat_short([
                        short_command_arg!("["),
                        domain_short,
                        short_command_arg!("|"),
                        path_short,
                        short_command_arg!("|"),
                        ShortCommandArg::from(n32),
                        ShortCommandArg::from(n64),
                    ]);
                    prop_assert_eq!(
                        combined.as_str(),
                        format!("[{left}|{}|{n32}{n64}", path.as_str())
                    );

                    let chars: Vec<CommandChar> =
                        CommandArg::from_domain(&cli_arg).chars().collect();
                    let capped = ShortCommandArg::from_chars_capped(chars, cap);
                    prop_assert!(capped.as_str().len() <= cap.min(MAX_SHORT_COMMAND_ARG_BYTES));
                    prop_assert!(left.starts_with(capped.as_str()));

                    let (multi, ok1) = ShortCommandArg::empty().try_push_char_within(
                        CommandChar::const_new::<'a'>(),
                        MAX_SHORT_COMMAND_ARG_BYTES + 1,
                    );
                    let (multi, ok2) =
                        multi.try_push_char_within(CommandChar::const_new::<'é'>(), 16);
                    let (multi, ok3) =
                        multi.try_push_char_within(CommandChar::const_new::<'€'>(), 16);
                    let (multi, ok4) =
                        multi.try_push_char_within(CommandChar::const_new::<'😀'>(), 16);
                    let (multi, ok5) =
                        multi.try_push_char_within(CommandChar::const_new::<'x'>(), 2);
                    prop_assert!(ok1 && ok2 && ok3 && ok4 && !ok5);
                    prop_assert_eq!(multi.as_str(), "aé€😀");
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

    mod from_path_text {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, OutputSchemaPath};

        proptest! {
            #[test]
            fn preserves_exact_validated_path_bytes_across_utf8_widths(
                seg in "[a-zA-Z0-9é日😀_-]{1,24}",
            ) {
                let raw = format!("/tmp/{seg}/schema.json");
                let path = OutputSchemaPath::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let arg = CommandArg::from_path_text(&path);
                prop_assert_eq!(arg.as_str(), raw.as_str());
                prop_assert!(!arg.as_str().contains('\0'));
            }
        }
    }

    mod from_prompt {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, PromptText};

        proptest! {
            #[test]
            fn preserves_exact_validated_prompt_bytes(raw in "[^\\x00]{1,64}") {
                let prompt = PromptText::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let arg = CommandArg::from_prompt(&prompt);
                prop_assert_eq!(arg.as_str(), raw.as_str());
                prop_assert!(!arg.as_str().contains('\0'));
            }
        }
    }

    mod from_static_str {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CommandArg, CommandArgs, StaticArgStr};

        const VALID_SAMPLES: &[&str] = &["", "-q", "-sS", "--globoff", "\n%{http_code}", "-K", "-"];
        const INVALID_SAMPLES: &[&str] = &["\0", "a\0", "\0b", "mid\0nul"];

        proptest! {
            #[test]
            fn accepts_nul_free_static_slices_and_rejects_embedded_nul(
                valid_idx in 0usize..7usize,
                invalid_idx in 0usize..4usize,
            ) {
                let empty = StaticArgStr::empty();
                prop_assert_eq!(empty.as_str(), "");
                let empty_arg = CommandArg::from_static_str(empty);
                prop_assert_eq!(empty_arg.as_str(), "");

                let sample = VALID_SAMPLES[valid_idx];
                let parsed = StaticArgStr::try_new(sample);
                prop_assert!(parsed.is_some());
                if let Some(arg_str) = parsed {
                    let cloned = arg_str;
                    prop_assert_eq!(arg_str, cloned);
                    let dbg = format!("{arg_str:?}");
                    prop_assert!(dbg.contains("StaticArgStr"));
                    prop_assert_eq!(arg_str.as_str(), sample);
                    let cmd_arg = CommandArg::from_static_str(arg_str);
                    prop_assert_eq!(cmd_arg.as_str(), sample);
                    let args = CommandArgs::from_validated_array([cmd_arg]);
                    prop_assert_eq!(args.len(), 1);
                    prop_assert_eq!(args[0].as_str(), sample);
                }

                prop_assert_eq!(StaticArgStr::try_new(INVALID_SAMPLES[invalid_idx]), None);
            }
        }
    }

    mod concat_slice {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArg;

        proptest! {
            #[test]
            fn concatenates_arbitrary_validated_parts_in_order(
                raws in prop::collection::vec("[a-zA-Z0-9é=_-]{0,12}", 0..6),
            ) {
                let mut parts = Vec::with_capacity(raws.len());
                for raw in &raws {
                    let arg = CommandArg::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    parts.push(arg);
                }
                let expected: String = raws.concat();
                let combined = CommandArg::concat_slice(&parts);
                prop_assert_eq!(combined.as_str(), expected.as_str());
                prop_assert!(!combined.as_str().contains('\0'));
            }
        }
    }

    mod schemars {
        mod json_schema {
            mod inline_schema {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArg;

                proptest! {
                    #[test]
                    fn marks_command_arg_schema_inline(_seed in 0u8..=4u8) {
                        prop_assert!(CommandArg::inline_schema());
                    }
                }
            }

            mod schema_name {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArg;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_name(_seed in 0u8..=4u8) {
                        let name = CommandArg::schema_name();
                        prop_assert_eq!(name.as_ref(), "CommandArg");
                    }
                }
            }

            mod schema_id {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArg;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_id(_seed in 0u8..=4u8) {
                        let id = CommandArg::schema_id();
                        prop_assert_eq!(id.as_ref(), "symbiote_adapter_cli::CommandArg");
                    }
                }
            }

            proptest::proptest! {
                #[test]
                fn emits_exact_nul_excluding_string_schema(_seed in 0u8..=4u8) {
                    let schema = schemars::schema_for!(symbiote_adapter_cli::CommandArg);
                    let obj = schema.as_object();
                    proptest::prop_assert_eq!(
                        obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                        Some("string")
                    );
                    proptest::prop_assert_eq!(
                        obj.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                        Some("^[^\\u0000]*$")
                    );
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

        mod symbiote_provider_contract {
            mod prompt_text {
                use proptest::prelude::*;
                use symbiote_adapter_cli::{CommandArg, PromptText};

                proptest! {
                    #[test]
                    fn converts_validated_prompt_text_without_nul(raw in "[^\\x00]{1,64}") {
                        let prompt = PromptText::try_new(raw.clone())
                            .map_err(|err| TestCaseError::fail(err.to_string()))?;
                        let arg = CommandArg::from(&prompt);
                        prop_assert_eq!(arg.as_str(), raw.as_str());
                        prop_assert!(!arg.as_str().contains('\0'));
                    }
                }
            }
        }
    }
}

mod command_args {
    mod default {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArgs;

        proptest! {
            #[test]
            fn yields_empty_validated_args(_seed in 0u8..=4u8) {
                let args = CommandArgs::default();
                prop_assert!(args.is_empty());
                prop_assert_eq!(args, CommandArgs::empty());
            }
        }
    }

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
                prop_assert!(valid.is_ok());
                if let Ok(args) = &valid {
                    prop_assert_eq!(args.as_slice(), before.as_slice());
                    if let Some(first) = args.as_slice().first() {
                        let expected = before[0].as_str();
                        let borrowed_str: &str = core::borrow::Borrow::borrow(first);
                        let as_ref_str: &str = first.as_ref();
                        let as_ref_os: &std::ffi::OsStr = first.as_ref();
                        let as_ref_path: &std::path::Path = first.as_ref();
                        prop_assert_eq!(borrowed_str, expected);
                        prop_assert_eq!(as_ref_str, expected);
                        prop_assert_eq!(as_ref_os, std::ffi::OsStr::new(expected));
                        prop_assert_eq!(as_ref_path, std::path::Path::new(expected));
                        prop_assert_eq!(first.to_string(), expected);
                        prop_assert_eq!(first, expected);
                        prop_assert!(<symbiote_adapter_cli::CommandArg as PartialEq<str>>::eq(
                            first, expected
                        ));
                        prop_assert!(<symbiote_adapter_cli::CommandArg as PartialEq<String>>::eq(
                            first,
                            &before[0],
                        ));
                        prop_assert_eq!(
                            serde_json::to_string(first).ok(),
                            serde_json::to_string(&before[0]).ok()
                        );
                    }
                }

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
                prop_assert_eq!(MAX_COMMAND_ARGS, 128);
                let max_raw: Vec<String> =
                    (0..128).map(|idx| format!("--{prefix}-{idx}")).collect();
                let at_max = CommandArgs::try_new(max_raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(at_max.as_slice(), max_raw.as_slice());
                prop_assert!(CommandArgs::try_new(vec!["x".to_owned(); 129]).is_err());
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
                prop_assert!(args.is_ok());
                if let Ok(args) = &args {
                    prop_assert_eq!(args.as_slice(), &[a.clone(), b.clone()][..]);
                }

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

                    let spec = build_command_spec_with_output_schema(&cfg, &prompt, schema.as_ref())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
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

                    let nul_err = PromptText::try_new(format!("sekrit-{prompt_raw}\0tail"));
                    prop_assert!(nul_err.is_err());
                    if let Err(err) = nul_err {
                        let msg = err.to_string();
                        prop_assert!(msg.contains("NUL byte"), "{msg}");
                        prop_assert!(!msg.contains("sekrit"), "{msg}");
                    }
                }
            }
        }
    }

    mod as_slice {
        use proptest::prelude::*;
        use symbiote_adapter_cli::CommandArgs;

        proptest! {
            #[test]
            fn borrows_exact_ordered_validated_slice(
                raws in prop::collection::vec("[a-z0-9_-]{1,12}", 0..8),
            ) {
                let args = CommandArgs::try_new(raws.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(args.as_slice(), raws.as_slice());
            }
        }
    }

    mod schemars {
        mod json_schema {
            mod inline_schema {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArgs;

                proptest! {
                    #[test]
                    fn marks_command_args_schema_inline(_seed in 0u8..=4u8) {
                        prop_assert!(CommandArgs::inline_schema());
                    }
                }
            }

            mod schema_name {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArgs;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_name(_seed in 0u8..=4u8) {
                        let name = CommandArgs::schema_name();
                        prop_assert_eq!(name.as_ref(), "CommandArgs");
                    }
                }
            }

            mod schema_id {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArgs;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_id(_seed in 0u8..=4u8) {
                        let id = CommandArgs::schema_id();
                        prop_assert_eq!(id.as_ref(), "symbiote_adapter_cli::CommandArgs");
                    }
                }
            }

            proptest::proptest! {
                #[test]
                fn emits_exact_bounded_nul_excluding_array_schema(_seed in 0u8..=4u8) {
                    let schema = schemars::schema_for!(symbiote_adapter_cli::CommandArgs);
                    let obj = schema.as_object();
                    proptest::prop_assert_eq!(
                        obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                        Some("array")
                    );
                    proptest::prop_assert_eq!(symbiote_adapter_cli::MAX_COMMAND_ARGS, 128);
                    proptest::prop_assert_eq!(
                        obj.and_then(|m| m.get("maxItems")).and_then(serde_json::Value::as_u64),
                        Some(128)
                    );
                    let items =
                        obj.and_then(|m| m.get("items")).and_then(serde_json::Value::as_object);
                    proptest::prop_assert_eq!(
                        items.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                        Some("string")
                    );
                    proptest::prop_assert_eq!(
                        items.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                        Some("^[^\\u0000]*$")
                    );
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
                fn round_trips_valid_args_and_rejects_nul_at_first_middle_or_final_position(
                    before in prop::collection::vec("[a-z0-9_-]{1,8}", 0..4),
                    after in prop::collection::vec("[a-z0-9_-]{1,8}", 0..4),
                    prefix in "[a-z0-9_-]{1,8}",
                    suffix in "[a-z0-9_-]{1,8}",
                ) {
                    let mut all_valid = before.clone();
                    all_valid.extend(after.iter().cloned());
                    let ok_json = serde_json::to_string(&all_valid)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let decoded = serde_json::from_str::<CommandArgs>(&ok_json)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    prop_assert_eq!(decoded.as_slice(), all_valid.as_slice());

                    let prefix_canary = format!("pref-{prefix}-guard");
                    let suffix_canary = format!("suff-{suffix}-guard");
                    let bad_index = before.len() + 1;
                    let mut bad_args = before;
                    bad_args.push(format!("{prefix_canary}\0{suffix_canary}"));
                    bad_args.extend(after);
                    let bad_json = serde_json::to_string(&bad_args)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let bad_err = serde_json::from_str::<CommandArgs>(&bad_json);
                    let Err(err) = bad_err else {
                        return Err(TestCaseError::fail("expected NUL deserialization rejection"));
                    };
                    let msg = err.to_string();
                    let expected_pos = format!("command argument {bad_index}");
                    prop_assert!(msg.contains(&expected_pos), "{msg}");
                    prop_assert!(!msg.contains(&prefix_canary), "{msg}");
                    prop_assert!(!msg.contains(&suffix_canary), "{msg}");
                    let max_raw: Vec<String> =
                        (0..128).map(|idx| format!("--{prefix}-{idx}")).collect();
                    let max_json = serde_json::to_string(&max_raw)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let decoded_max = serde_json::from_str::<CommandArgs>(&max_json)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    prop_assert_eq!(decoded_max.as_slice(), max_raw.as_slice());
                    let mut over_raw = max_raw;
                    over_raw.push(format!("--{suffix}-128"));
                    let over_json = serde_json::to_string(&over_raw)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    prop_assert!(serde_json::from_str::<CommandArgs>(&over_json).is_err());
                    prop_assert!(serde_json::from_str::<CommandArgs>("123").is_err());
                }
            }
        }
    }
}

mod program_name {
    mod schemars {
        mod json_schema {
            mod inline_schema {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::ProgramName;

                proptest! {
                    #[test]
                    fn marks_program_name_schema_inline(_seed in 0u8..=4u8) {
                        prop_assert!(ProgramName::inline_schema());
                    }
                }
            }

            mod schema_name {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::ProgramName;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_name(_seed in 0u8..=4u8) {
                        let prog_name = ProgramName::schema_name();
                        prop_assert_eq!(prog_name.as_ref(), "ProgramName");
                    }
                }
            }

            mod schema_id {
                use proptest::prelude::*;
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::ProgramName;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_id(_seed in 0u8..=4u8) {
                        let prog_id = ProgramName::schema_id();
                        prop_assert_eq!(prog_id.as_ref(), "symbiote_adapter_cli::ProgramName");
                    }
                }
            }

            proptest::proptest! {
                #[test]
                fn emits_exact_bounded_path_text_schema_matching_constructor_and_serde(
                    name in "[a-zA-Z0-9._/-]{1,24}",
                ) {
                    const EXPECTED_PATTERN: &str = concat!(
                        "^[\\u0009\\u000a\\u000c\\u000d ]*",
                        "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]",
                        "(?:[^\\u0000-\\u001f\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]*",
                        "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd])?",
                        "[\\u0009\\u000a\\u000c\\u000d ]*$",
                    );

                    let prog_schema = schemars::schema_for!(symbiote_adapter_cli::ProgramName);
                    let prog_obj = prog_schema.as_object();
                    proptest::prop_assert_eq!(
                        prog_obj.and_then(|m| m.get("title")).and_then(serde_json::Value::as_str),
                        Some("ProgramName")
                    );
                    proptest::prop_assert_eq!(
                        prog_obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                        Some("string")
                    );
                    proptest::prop_assert_eq!(
                        prog_obj
                            .and_then(|m| m.get("minLength"))
                            .and_then(serde_json::Value::as_u64),
                        Some(1)
                    );
                    proptest::prop_assert_eq!(
                        prog_obj
                            .and_then(|m| m.get("maxLength"))
                            .and_then(serde_json::Value::as_u64),
                        Some(256)
                    );
                    proptest::prop_assert_eq!(
                        prog_obj
                            .and_then(|m| m.get("pattern"))
                            .and_then(serde_json::Value::as_str),
                        Some(EXPECTED_PATTERN)
                    );

                    let padded = format!("\t{name}\n");
                    let parsed = symbiote_adapter_cli::ProgramName::try_new(padded.clone())
                        .map_err(|err| proptest::test_runner::TestCaseError::fail(err.to_string()))?;
                    proptest::prop_assert_eq!(parsed.as_str(), name.as_str());
                    let padded_json = serde_json::to_string(&padded)
                        .map_err(|err| proptest::test_runner::TestCaseError::fail(err.to_string()))?;
                    let decoded =
                        serde_json::from_str::<symbiote_adapter_cli::ProgramName>(&padded_json)
                            .map_err(|err| proptest::test_runner::TestCaseError::fail(err.to_string()))?;
                    proptest::prop_assert_eq!(decoded.as_str(), name.as_str());

                    for bad in [
                        " \t\n\r ".to_owned(),
                        format!("{name}\0"),
                        format!("{name}\u{0085}"),
                        format!("{name}\u{202e}"),
                        format!("{name}\u{fffd}"),
                    ] {
                        proptest::prop_assert!(
                            symbiote_adapter_cli::ProgramName::try_new(bad.clone()).is_err()
                        );
                        let bad_json = serde_json::to_string(&bad).map_err(|err| {
                            proptest::test_runner::TestCaseError::fail(err.to_string())
                        })?;
                        proptest::prop_assert!(
                            serde_json::from_str::<symbiote_adapter_cli::ProgramName>(&bad_json)
                                .is_err()
                        );
                    }
                }
            }
        }
    }
}

mod short_command_arg {
    mod from_chars_capped {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            CommandArg, CommandChar, MAX_SHORT_COMMAND_ARG_BYTES, ShortCommandArg,
        };

        proptest! {
            #[test]
            fn collects_longest_char_prefix_within_byte_cap(
                raw in "[a-z0-9é€😀_-]{0,16}",
                cap in 0usize..24,
            ) {
                let arg = CommandArg::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let chars: Vec<CommandChar> = arg.chars().collect();
                let capped = ShortCommandArg::from_chars_capped(chars, cap);
                let bound = cap.min(MAX_SHORT_COMMAND_ARG_BYTES);
                prop_assert!(capped.as_str().len() <= bound);
                prop_assert!(raw.starts_with(capped.as_str()));
                if let Some(next_ch) = raw[capped.as_str().len()..].chars().next() {
                    prop_assert!(capped.as_str().len() + next_ch.len_utf8() > bound);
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
