mod command_char {
    mod const_new {
        use symbiote_adapter_cli::{CommandArgBoundedStrPredicate, CommandChar};

        #[test]
        fn builds_non_nul_command_chars_at_compile_time() {
            assert_eq!(CommandChar::const_new::<'-'>().as_char(), '-');
            assert_eq!(CommandChar::const_new::<'a'>().as_char(), 'a');
            assert_eq!(CommandChar::const_new::<'é'>().as_char(), 'é');
            assert_eq!(
                <verin::LenBytesEither<1, 131_072> as CommandArgBoundedStrPredicate<_>>::MAX_BYTES,
                131_072
            );
            assert_eq!(
                <verin::LenBytesEither<131_072, 1> as CommandArgBoundedStrPredicate<_>>::MAX_BYTES,
                131_072
            );
            assert_eq!(<verin::LenBytes<1, 42> as CommandArgBoundedStrPredicate<_>>::MAX_BYTES, 42);
            assert_eq!(<verin::LenChars<1, 10> as CommandArgBoundedStrPredicate<_>>::MAX_BYTES, 40);
        }
    }

    mod as_char {
        use symbiote_adapter_cli::CommandArg;

        #[test]
        fn returns_exact_non_nul_scalar_from_validated_argument() {
            let arg = CommandArg::try_new("-q7".to_owned()).expect("valid arg");
            let chars: Vec<char> =
                arg.chars().map(symbiote_adapter_cli::CommandChar::as_char).collect();
            assert_eq!(chars, vec!['-', 'q', '7']);
        }
    }

    mod to_ascii_uppercase {
        use symbiote_adapter_cli::CommandChar;

        #[test]
        fn uppercases_ascii_letters_without_introducing_nul() {
            let lower = static_command_arg!("a").chars().next().expect("a");
            assert_eq!(lower.as_char(), 'a');
            assert_eq!(lower.to_ascii_uppercase().as_char(), 'A');
            assert_eq!(CommandChar::const_new::<'z'>().to_ascii_uppercase().as_char(), 'Z');
            let dash = static_command_arg!("-").chars().next().expect("dash");
            assert_eq!(dash.to_ascii_uppercase().as_char(), '-');
            assert_eq!(CommandChar::const_new::<'~'>().to_ascii_uppercase().as_char(), '~');
            assert_eq!(CommandChar::const_new::<'é'>().to_ascii_uppercase().as_char(), 'é');
        }
    }
}

mod command_arg {
    mod try_new {
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES};

        #[test]
        fn accepts_nul_free_strings_and_rejects_nul_without_leaking_text() {
            let checked = CommandArg::try_new("ok".to_owned()).expect("ok");
            assert_eq!(checked.as_str(), "ok");

            let exact = CommandArg::try_new("a".repeat(MAX_COMMAND_ARG_BYTES)).expect("max ok");
            assert_eq!(exact.as_str().len(), MAX_COMMAND_ARG_BYTES);

            let too_long =
                CommandArg::try_new("s".repeat(MAX_COMMAND_ARG_BYTES + 1)).expect_err("too long");
            assert!(too_long.to_string().contains("131072"), "{too_long}");
            assert!(too_long.to_string().contains("131071"), "{too_long}");
            assert!(!too_long.to_string().contains("ssss"), "{too_long}");

            let err = CommandArg::try_new("secret\0val".to_owned()).expect_err("NUL must fail");
            assert!(err.to_string().contains("NUL byte"), "{err}");
            assert!(!err.to_string().contains("secret"), "{err}");
        }
    }

    mod try_from_prompt {
        use symbiote_adapter_cli::{
            CommandArg, MAX_COMMAND_ARG_BYTES, MAX_PROMPT_BYTES, PromptText,
        };

        #[test]
        fn accepts_up_to_131071_and_rejects_131072_without_echoing_payload() {
            let exact_prompt =
                PromptText::try_new("p".repeat(MAX_COMMAND_ARG_BYTES)).expect("131071 prompt");
            let exact_arg = CommandArg::try_from_prompt(&exact_prompt).expect("131071 arg");
            assert_eq!(exact_arg.as_str().len(), MAX_COMMAND_ARG_BYTES);

            let max_prompt =
                PromptText::try_new("z".repeat(MAX_PROMPT_BYTES)).expect("131072 prompt");
            let err = CommandArg::try_from_prompt(&max_prompt).expect_err("131072 must fail");
            assert!(err.to_string().contains("131072"), "{err}");
            assert!(err.to_string().contains("131071"), "{err}");
            assert!(!err.to_string().contains("zzzz"), "{err}");
        }
    }

    mod from_static {
        #[test]
        fn builds_arg_from_compile_time_checked_literal() {
            assert_eq!(static_command_arg!("").as_str(), "");
            assert_eq!(static_command_arg!("-q").as_str(), "-q");
        }
    }

    mod from_static_str {
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES, StaticArgStr};

        static MAX_STATIC_BYTES: [u8; MAX_COMMAND_ARG_BYTES] = [b'a'; MAX_COMMAND_ARG_BYTES];
        static OVERSIZED_STATIC_BYTES: [u8; MAX_COMMAND_ARG_BYTES + 1] =
            [b'a'; MAX_COMMAND_ARG_BYTES + 1];
        static MAX_STATIC_STR: &str = match core::str::from_utf8(&MAX_STATIC_BYTES) {
            Ok(s) => s,
            Err(_) => "",
        };
        static OVERSIZED_STATIC_STR: &str = match core::str::from_utf8(&OVERSIZED_STATIC_BYTES) {
            Ok(s) => s,
            Err(_) => "",
        };

        #[test]
        fn validates_length_and_nul_freedom_and_builds_command_arg_preserving_exact_text() {
            let empty = StaticArgStr::empty();
            assert_eq!(empty.as_str(), "");
            assert_eq!(CommandArg::from_static_str(empty).as_str(), "");
            assert_eq!(StaticArgStr::try_new(""), Some(empty));

            let valid = StaticArgStr::try_new("--globoff");
            assert!(valid.is_some());
            if let Some(arg_str) = valid {
                let copied = arg_str;
                let cloned = arg_str;
                assert_eq!(copied, cloned);
                assert_eq!(arg_str.as_str(), "--globoff");
                assert!(format!("{arg_str:?}").contains("--globoff"));
                assert_eq!(CommandArg::from_static_str(arg_str).as_str(), "--globoff");
            }

            let at_limit = StaticArgStr::try_new(MAX_STATIC_STR);
            assert_eq!(at_limit.map(|s| s.as_str().len()), Some(MAX_COMMAND_ARG_BYTES));
            assert_eq!(StaticArgStr::try_new(OVERSIZED_STATIC_STR), None);

            let with_newline = StaticArgStr::try_new("\n%{http_code}");
            assert_eq!(with_newline.map(StaticArgStr::as_str), Some("\n%{http_code}"));
            assert_eq!(StaticArgStr::try_new("bad\0arg"), None);
            assert_eq!(StaticArgStr::try_new("\0"), None);
        }
    }

    mod from_domain {
        use symbiote_adapter_cli::{CliArg, CommandArg};

        #[test]
        fn builds_arg_infallibly_from_nul_free_domain_type() {
            let cli_arg = CliArg::try_new("--verbose".to_owned()).expect("cli arg");
            let domain_arg = CommandArg::from_domain(&cli_arg);
            assert_eq!(domain_arg.as_str(), "--verbose");
        }
    }

    mod try_from_json {
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES};

        #[test]
        fn serializes_bounded_json_and_rejects_oversized_payload() {
            let json_val = serde_json::json!({"k": "a\0b"});
            let json_arg = CommandArg::try_from_json(&json_val).expect("small json");
            assert_eq!(json_arg.as_str(), r#"{"k":"a\u0000b"}"#);

            let huge = serde_json::Value::String("q".repeat(MAX_COMMAND_ARG_BYTES));
            let err = CommandArg::try_from_json(&huge).expect_err("oversized json must fail");
            assert!(err.to_string().contains("131073"), "{err}");
            assert!(err.to_string().contains("131071"), "{err}");
            assert!(!err.to_string().contains("qqqq"), "{err}");
        }
    }

    mod try_concat_slice {
        use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES};

        #[test]
        fn concatenates_slice_within_limit_and_reports_complete_overflow_total() {
            assert_eq!(CommandArg::try_concat_slice(&[]).expect("empty").as_str(), "");
            let pair = [static_command_arg!("a"), static_command_arg!("b")];
            assert_eq!(CommandArg::try_concat_slice(&pair).expect("pair").as_str(), "ab");

            let full = CommandArg::try_new("x".repeat(MAX_COMMAND_ARG_BYTES)).expect("131071");
            let parts = [full, static_command_arg!("y"), static_command_arg!("z")];
            let err = CommandArg::try_concat_slice(&parts).expect_err("3-part overflow must fail");
            assert!(err.to_string().contains("131073"), "{err}");
            assert!(err.to_string().contains("131071"), "{err}");
        }
    }

    mod try_concat {
        use symbiote_adapter_cli::{CommandArg, CommandArgs, MAX_COMMAND_ARG_BYTES};

        #[test]
        fn concatenates_within_limit_and_reports_complete_overflow_length_across_all_parts() {
            let empty = CommandArg::try_concat([]).expect("empty");
            assert_eq!(empty.as_str(), "");
            let ok = CommandArg::try_concat([static_command_arg!("a"), static_command_arg!("b")])
                .expect("pair");
            assert_eq!(ok.as_str(), "ab");

            // 3-part overflow must report complete total (131_071 + 1 + 1 = 131_073),
            // not the first overflowing prefix (131_072).
            let full = CommandArg::try_new("x".repeat(MAX_COMMAND_ARG_BYTES)).expect("131071");
            let err =
                CommandArg::try_concat([full, static_command_arg!("y"), static_command_arg!("z")])
                    .expect_err("3-part overflow must fail");
            assert!(err.to_string().contains("131073"), "{err}");
            assert!(err.to_string().contains("131071"), "{err}");

            // CommandArgs also rejects any single element past MAX_COMMAND_ARG_BYTES.
            let args_err =
                CommandArgs::try_new(vec!["ok".to_owned(), "m".repeat(MAX_COMMAND_ARG_BYTES + 1)])
                    .expect_err("oversized arg in CommandArgs must fail");
            assert!(args_err.to_string().contains("argument 2"), "{args_err}");
            assert!(args_err.to_string().contains("131072"), "{args_err}");
        }
    }

    mod try_push_char {
        use symbiote_adapter_cli::{CommandArg, CommandChar, MAX_COMMAND_ARG_BYTES};

        #[test]
        fn appends_within_limit_and_leaves_arg_unchanged_on_overflow() {
            let mut arg = CommandArg::try_new("a".repeat(MAX_COMMAND_ARG_BYTES - 1)).expect("near");
            assert!(arg.try_push_char(CommandChar::const_new::<'b'>()).is_ok());
            assert_eq!(arg.as_str().len(), MAX_COMMAND_ARG_BYTES);

            let snapshot = arg.as_str().to_owned();
            let err = arg
                .try_push_char(CommandChar::const_new::<'é'>())
                .expect_err("pushing past 131071 must fail");
            assert!(err.to_string().contains("131073"), "{err}");
            assert_eq!(arg.as_str(), snapshot);
        }
    }

    mod concat_short {
        use core::str::FromStr;

        use symbiote_adapter_cli::{
            CliArg, CommandArg, LINUX_MAX_ARG_STRLEN, MAX_AGY_PRINT_PROMPT_BYTES,
            MAX_COMMAND_ARG_BYTES, MAX_SHORT_COMMAND_ARG_BYTES, MAX_SHORT_COMMAND_ARG_PARTS,
            OutputSchemaPath, ShortCommandArg,
        };

        #[test]
        fn concatenates_bounded_short_fragments_in_exact_order() {
            assert_eq!(LINUX_MAX_ARG_STRLEN, 131_072);
            assert_eq!(MAX_COMMAND_ARG_BYTES, 131_071);
            assert_eq!(MAX_AGY_PRINT_PROMPT_BYTES, 131_063);
            assert_eq!(MAX_SHORT_COMMAND_ARG_BYTES, 16_384);
            assert_eq!(MAX_SHORT_COMMAND_ARG_PARTS, 7);
            assert_eq!(CommandArg::concat_short([]).as_str(), "");
            let cli_arg = CliArg::from_str("--flag").expect("cli arg");
            let path = OutputSchemaPath::from_str("/tmp/a\"b\\c.json").expect("path");
            let combined = CommandArg::concat_short([
                short_command_arg!("p:"),
                ShortCommandArg::from_domain(&cli_arg),
                short_command_arg!(":"),
                ShortCommandArg::from(&path),
                short_command_arg!(":"),
                ShortCommandArg::from(7_u32),
                ShortCommandArg::from(42_u64),
            ]);
            assert_eq!(combined.as_str(), "p:--flag:/tmp/a\"b\\c.json:742");
        }
    }

    mod chars {
        use symbiote_adapter_cli::{CommandArg, CommandChar};

        #[test]
        fn yields_all_validated_non_nul_characters_in_order() {
            assert_eq!(static_command_arg!("").chars().count(), 0);
            let arg = CommandArg::try_new("a-7".to_owned()).expect("valid arg");
            let chars: Vec<char> = arg.chars().map(CommandChar::as_char).collect();
            assert_eq!(chars, vec!['a', '-', '7']);
            assert_eq!(CommandChar::const_new::<'a'>().to_ascii_uppercase().as_char(), 'A');
        }
    }

    mod pop {
        use symbiote_adapter_cli::CommandChar;

        #[test]
        fn removes_last_validated_character_and_returns_none_when_empty() {
            let mut arg = static_command_arg!("ab");
            assert_eq!(arg.pop().map(CommandChar::as_char), Some('b'));
            assert_eq!(arg.as_str(), "a");
            assert_eq!(arg.pop().map(CommandChar::as_char), Some('a'));
            assert_eq!(arg.as_str(), "");
            assert_eq!(arg.pop(), None);
        }
    }

    mod as_str {
        use symbiote_adapter_cli::CommandArg;

        #[test]
        fn borrows_exact_underlying_string_slice() {
            let arg = CommandArg::try_new("--flag=value".to_owned()).expect("valid arg");
            assert_eq!(arg.as_str(), "--flag=value");
            assert_eq!(static_command_arg!("").as_str(), "");
        }
    }

    mod into_inner {
        use symbiote_adapter_cli::CommandArg;

        #[test]
        fn unwraps_exact_owned_string() {
            let arg = CommandArg::try_new("--flag=value".to_owned()).expect("valid arg");
            assert_eq!(arg.into_inner(), "--flag=value");
            assert_eq!(static_command_arg!("").into_inner(), "");
        }
    }

    mod from {
        mod u32 {
            use symbiote_adapter_cli::CommandArg;

            #[test]
            fn formats_unsigned_32_bit_integers_in_decimal() {
                assert_eq!(CommandArg::from(0_u32).as_str(), "0");
                assert_eq!(CommandArg::from(7_u32).as_str(), "7");
                assert_eq!(CommandArg::from(u32::MAX).as_str(), u32::MAX.to_string());
            }
        }

        mod u64 {
            use symbiote_adapter_cli::CommandArg;

            #[test]
            fn formats_unsigned_64_bit_integers_in_decimal() {
                assert_eq!(CommandArg::from(0_u64).as_str(), "0");
                assert_eq!(CommandArg::from(42_u64).as_str(), "42");
                assert_eq!(CommandArg::from(u64::MAX).as_str(), u64::MAX.to_string());
            }
        }

        mod symbiote_provider_contract {
            mod prompt_text {
                use core::str::FromStr;

                use symbiote_adapter_cli::{CommandArg, MAX_COMMAND_ARG_BYTES, PromptText};

                #[test]
                fn converts_bounded_prompt_text_and_rejects_131072_byte_prompt() {
                    let prompt = PromptText::from_str("hello\nworld").expect("prompt");
                    let arg = CommandArg::try_from(&prompt).expect("bounded prompt");
                    assert_eq!(arg.as_str(), "hello\nworld");
                    assert!(!arg.as_str().contains('\0'));

                    let max_prompt =
                        PromptText::try_new("p".repeat(MAX_COMMAND_ARG_BYTES + 1)).expect("131072");
                    assert!(CommandArg::try_from(&max_prompt).is_err());
                }
            }
        }
    }

    mod from_path_text {
        use core::str::FromStr;

        use symbiote_adapter_cli::{CommandArg, OutputSchemaPath};

        #[test]
        fn converts_validated_path_text_preserving_multibyte_utf8_without_nul() {
            let path = OutputSchemaPath::from_str("/tmp/café-日-😀/schema.json").expect("path");
            let arg = CommandArg::from_path_text(&path);
            assert_eq!(arg.as_str(), path.as_str());
            assert!(!arg.as_str().contains('\0'));
        }
    }

    mod schemars {
        mod json_schema {
            mod inline_schema {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArg;

                #[test]
                fn marks_command_arg_schema_inline() {
                    assert!(CommandArg::inline_schema());
                }
            }

            mod schema_name {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArg;

                #[test]
                fn reports_canonical_schema_name() {
                    assert_eq!(CommandArg::schema_name().as_ref(), "CommandArg");
                }
            }

            mod schema_id {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArg;

                #[test]
                fn reports_canonical_schema_id() {
                    assert_eq!(
                        CommandArg::schema_id().as_ref(),
                        "symbiote_adapter_cli::CommandArg"
                    );
                }
            }

            #[test]
            fn emits_nul_excluding_bounded_string_schema() {
                let schema = schemars::schema_for!(symbiote_adapter_cli::CommandArg);
                let obj = schema.as_object();
                assert_eq!(
                    obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                    Some("string")
                );
                assert_eq!(
                    obj.and_then(|m| m.get("maxLength")).and_then(serde_json::Value::as_u64),
                    Some(symbiote_adapter_cli::MAX_COMMAND_ARG_BYTES as u64)
                );
                let desc = obj
                    .and_then(|m| m.get("description"))
                    .and_then(serde_json::Value::as_str)
                    .expect("CommandArg schema description");
                assert!(desc.contains("Unicode characters"), "{desc}");
                assert!(desc.contains("131,071 UTF-8 bytes"), "{desc}");
                assert_eq!(
                    obj.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                    Some("^[^\\u0000]*$")
                );

                let args_schema = schemars::schema_for!(symbiote_adapter_cli::CommandArgs);
                let args_desc = args_schema
                    .as_object()
                    .and_then(|m| m.get("description"))
                    .and_then(serde_json::Value::as_str)
                    .expect("CommandArgs schema description");
                assert!(args_desc.contains("Unicode characters"), "{args_desc}");
                assert!(args_desc.contains("131,071 UTF-8 bytes"), "{args_desc}");

                // 65_536 * 'é' has 65_536 Unicode chars (<= 131_071 maxLength) but
                // 131_072 UTF-8 bytes (> 131_071), so CommandArgs deserialization rejects it.
                let over_utf8 = "é".repeat(65_536);
                assert_eq!((over_utf8.chars().count(), over_utf8.len()), (65_536, 131_072));
                let json = serde_json::to_string(&vec![over_utf8]).expect("json");
                let err = serde_json::from_str::<symbiote_adapter_cli::CommandArgs>(&json)
                    .expect_err("131072-byte UTF-8 arg must fail deserialization");
                assert!(err.to_string().contains("131072"), "{err}");
                assert!(err.to_string().contains("131071"), "{err}");
            }
        }
    }
}

mod command_args {
    mod try_new {
        use symbiote_adapter_cli::{CommandArg, CommandArgs, MAX_COMMAND_ARGS};

        #[test]
        fn validates_bounds_and_rejects_nul_bytes_without_leaking_text() {
            let valid = CommandArgs::try_new(vec!["--sandbox".to_owned(), "value".to_owned()]);
            assert_eq!(
                valid.as_ref().map(|a| a
                    .as_slice()
                    .iter()
                    .map(CommandArg::as_str)
                    .collect::<Vec<_>>()),
                Ok(vec!["--sandbox", "value"])
            );
            if let Ok(args) = &valid {
                let first = &args[0];
                let borrowed_str: &str = core::borrow::Borrow::borrow(first);
                let as_ref_str: &str = first.as_ref();
                let as_ref_os: &std::ffi::OsStr = first.as_ref();
                let as_ref_path: &std::path::Path = first.as_ref();
                assert_eq!(borrowed_str, "--sandbox");
                assert_eq!(as_ref_str, "--sandbox");
                assert_eq!(as_ref_os, std::ffi::OsStr::new("--sandbox"));
                assert_eq!(as_ref_path, std::path::Path::new("--sandbox"));
                assert_eq!(first.to_string(), "--sandbox");
                assert_eq!(first, "--sandbox");
                assert_eq!(*first, *"--sandbox");
                let expected_owned = String::from("--sandbox");
                assert_eq!(*first, expected_owned);
                assert_eq!(serde_json::to_string(first).ok().as_deref(), Some("\"--sandbox\""));
            }
            let nul_err = CommandArgs::try_new(vec!["--ok".to_owned(), "secret\0arg".to_owned()])
                .expect_err("NUL byte must fail closed");
            assert!(nul_err.to_string().contains("command argument 2"), "{nul_err}");
            assert!(!nul_err.to_string().contains("secret"), "{nul_err}");
            let first_nul = CommandArgs::try_new(vec!["\0".to_owned()])
                .expect_err("leading NUL byte must fail closed");
            assert!(first_nul.to_string().contains("command argument 1"), "{first_nul}");
            assert_eq!(MAX_COMMAND_ARGS, 128);
            let max_raw: Vec<String> = (0..128).map(|idx| format!("--arg-{idx}")).collect();
            let at_max = CommandArgs::try_new(max_raw.clone()).expect("128 args must be accepted");
            assert_eq!(at_max.len(), 128);
            assert_eq!(
                at_max.as_slice().iter().map(CommandArg::as_str).collect::<Vec<_>>(),
                max_raw.iter().map(String::as_str).collect::<Vec<_>>()
            );
            let too_many = CommandArgs::try_new(vec!["x".to_owned(); 129]);
            assert!(too_many.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(err) = too_many {
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod from_array {
        use symbiote_adapter_cli::{CommandArg, CommandArgs};

        #[test]
        fn builds_bounded_args_and_rejects_nul_bytes_without_leaking_text() {
            let args = CommandArgs::from_array(["-q".to_owned(), "-sS".to_owned()]);
            assert_eq!(
                args.as_ref().map(|a| a
                    .as_slice()
                    .iter()
                    .map(CommandArg::as_str)
                    .collect::<Vec<_>>()),
                Ok(vec!["-q", "-sS"])
            );
            let nul_err = CommandArgs::from_array(["--ok".to_owned(), "secret\0arg".to_owned()])
                .expect_err("NUL byte must fail closed");
            assert!(nul_err.to_string().contains("command argument 2"), "{nul_err}");
            assert!(!nul_err.to_string().contains("secret"), "{nul_err}");
        }
    }

    mod from_validated_array {
        use symbiote_adapter_cli::{CliArg, CommandArg, CommandArgs};

        #[test]
        fn builds_nul_free_args_from_validated_command_arg_constructors() {
            let static_arg = static_command_arg!("-q");
            let num32 = CommandArg::from(7_u32);
            let num64 = CommandArg::from(42_u64);
            let cli_arg = CliArg::try_new("--verbose".to_owned()).expect("cli arg");
            let domain_arg = CommandArg::from_domain(&cli_arg);
            let json_val = serde_json::json!({"k": "a\0b"});
            let json_arg = CommandArg::try_from_json(&json_val).expect("small json");
            let combined =
                CommandArg::try_concat([static_arg.clone(), num32.clone()]).expect("small concat");

            let args = CommandArgs::from_validated_array([
                static_arg, num32, num64, domain_arg, json_arg, combined,
            ]);
            assert_eq!(args.len(), 6);
            assert_eq!(args[0], "-q");
            assert_eq!(args[1], "7");
            assert_eq!(args[2], "42");
            assert_eq!(args[3], "--verbose");
            assert_eq!(args[4], json_val.to_string());
            assert_eq!(args[5], "-q7");
        }
    }

    mod from_provider_parts {
        use core::str::FromStr;

        use symbiote_adapter_cli::{
            CliArg, CliProviderConfig, CommandArgs, ExtraCliArgs, ModelName, OutputSchemaPath,
            PromptText, build_command_spec_with_output_schema, provider_response_json_schema,
        };

        #[test]
        fn orders_prefix_schema_model_prompt_and_extra_args_deterministically() {
            let prompt = PromptText::from_str("hello").expect("prompt");
            let schema_path = OutputSchemaPath::from_str("/tmp/schema.json").expect("schema");
            let extra_arg = CliArg::from_str("--verbose").expect("extra");
            let extra = ExtraCliArgs::try_new(vec![extra_arg]).expect("extra args");

            let mut codex = CliProviderConfig::codex();
            codex.model = Some(ModelName::from_str("gpt-5").expect("model"));
            codex.extra_args = extra;
            let codex_spec =
                build_command_spec_with_output_schema(&codex, &prompt, Some(&schema_path))
                    .expect("codex spec");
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
                    "--output-schema",
                    "/tmp/schema.json",
                    "--model",
                    "gpt-5",
                    "-",
                    "--verbose",
                ]
            );

            let agy_spec =
                build_command_spec_with_output_schema(&CliProviderConfig::agy(), &prompt, None)
                    .expect("agy spec");
            let expected_schema = provider_response_json_schema().to_string();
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
                    "--print=hello",
                ]
            );

            let codex_min =
                build_command_spec_with_output_schema(&CliProviderConfig::codex(), &prompt, None)
                    .expect("codex min spec");
            assert_eq!(
                codex_min.args.as_slice(),
                &[
                    "exec",
                    "--json",
                    "--ephemeral",
                    "--sandbox",
                    "read-only",
                    "--color",
                    "never",
                    "-",
                ]
            );

            // Every accepted CommandSpec's CommandArgs round-trips cleanly through serde_json.
            for spec in [&codex_spec, &agy_spec, &codex_min] {
                let encoded = serde_json::to_string(&spec.args).expect("serialize args");
                let decoded: CommandArgs =
                    serde_json::from_str(&encoded).expect("deserialize args");
                assert_eq!(decoded, spec.args);
            }

            // Embedded NUL is rejected at PromptText construction before reaching provider specs.
            let nul_err = PromptText::try_new("secret\0prompt".to_owned())
                .expect_err("embedded NUL in PromptText must fail closed");
            assert!(nul_err.to_string().contains("NUL byte"), "{nul_err}");
            assert!(!nul_err.to_string().contains("secret"), "{nul_err}");
        }
    }

    mod as_slice {
        use symbiote_adapter_cli::CommandArgs;

        #[test]
        fn borrows_exact_ordered_validated_slice() {
            let empty = CommandArgs::empty();
            assert_eq!(empty.as_slice(), <&[&str]>::default());
            let args = CommandArgs::from_validated_array([
                static_command_arg!("--sandbox"),
                static_command_arg!("read-only"),
            ]);
            assert_eq!(args.as_slice(), ["--sandbox", "read-only"]);
        }
    }

    mod schemars {
        mod json_schema {
            mod inline_schema {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArgs;

                #[test]
                fn marks_command_args_schema_inline() {
                    assert!(CommandArgs::inline_schema());
                }
            }

            mod schema_name {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArgs;

                #[test]
                fn reports_canonical_schema_name() {
                    assert_eq!(CommandArgs::schema_name().as_ref(), "CommandArgs");
                }
            }

            mod schema_id {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::CommandArgs;

                #[test]
                fn reports_canonical_schema_id() {
                    assert_eq!(
                        CommandArgs::schema_id().as_ref(),
                        "symbiote_adapter_cli::CommandArgs"
                    );
                }
            }

            #[test]
            fn emits_bounded_array_schema_with_nul_excluding_items() {
                let schema = schemars::schema_for!(symbiote_adapter_cli::CommandArgs);
                let obj = schema.as_object();
                assert_eq!(
                    obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                    Some("array")
                );
                assert_eq!(symbiote_adapter_cli::MAX_COMMAND_ARGS, 128);
                assert_eq!(
                    obj.and_then(|m| m.get("maxItems")).and_then(serde_json::Value::as_u64),
                    Some(128)
                );
                let items = obj.and_then(|m| m.get("items")).and_then(serde_json::Value::as_object);
                assert_eq!(
                    items.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                    Some("string")
                );
                assert_eq!(
                    items.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                    Some("^[^\\u0000]*$")
                );
            }
        }
    }

    mod serde {
        mod deserialize {
            use symbiote_adapter_cli::CommandArgs;

            #[test]
            fn round_trips_valid_args_and_rejects_nul_bytes_at_first_middle_and_final_positions() {
                let valid = CommandArgs::try_new(vec!["--sandbox".to_owned()]);
                let encoded = valid.as_ref().ok().and_then(|a| serde_json::to_string(a).ok());
                assert_eq!(
                    encoded.as_deref().and_then(|s| serde_json::from_str::<CommandArgs>(s).ok()),
                    valid.ok()
                );

                let max_raw: Vec<String> = (0..128).map(|idx| format!("--arg-{idx}")).collect();
                let max_json = serde_json::to_string(&max_raw).expect("encode 128 args");
                let decoded_max = serde_json::from_str::<CommandArgs>(&max_json)
                    .expect("128 JSON args must be accepted");
                assert_eq!(decoded_max.as_slice(), max_raw.as_slice());
                let over_raw: Vec<String> = (0..129).map(|idx| format!("--arg-{idx}")).collect();
                let over_json = serde_json::to_string(&over_raw).expect("encode 129 args");
                assert!(serde_json::from_str::<CommandArgs>(&over_json).is_err());

                for (payload, expected_pos) in [
                    (r#"["pref-a\u0000suff-a","--tail-1","--tail-2"]"#, "command argument 1"),
                    (r#"["--head","pref-b\u0000suff-b","--tail"]"#, "command argument 2"),
                    (r#"["--head","--mid","pref-c\u0000suff-c"]"#, "command argument 3"),
                ] {
                    let nul_err = serde_json::from_str::<CommandArgs>(payload)
                        .expect_err("NUL byte in JSON must fail closed");
                    let msg = nul_err.to_string();
                    assert!(msg.contains(expected_pos), "{msg}");
                    assert!(!msg.contains("pref-"), "{msg}");
                    assert!(!msg.contains("suff-"), "{msg}");
                }
                assert!(serde_json::from_str::<CommandArgs>("123").is_err());
            }
        }
    }
}

mod program_name {
    mod schemars {
        mod json_schema {
            mod inline_schema {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::ProgramName;

                #[test]
                fn marks_program_name_schema_inline() {
                    assert!(ProgramName::inline_schema());
                }
            }

            mod schema_name {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::ProgramName;

                #[test]
                fn reports_canonical_schema_name() {
                    assert_eq!(ProgramName::schema_name().as_ref(), "ProgramName");
                }
            }

            mod schema_id {
                use schemars::JsonSchema as _;
                use symbiote_adapter_cli::ProgramName;

                #[test]
                fn reports_canonical_schema_id() {
                    assert_eq!(
                        ProgramName::schema_id().as_ref(),
                        "symbiote_adapter_cli::ProgramName"
                    );
                }
            }

            #[test]
            fn emits_bounded_string_schema_delegating_to_path_text_pattern() {
                const EXPECTED_PATTERN: &str = concat!(
                    "^[\\u0009\\u000a\\u000c\\u000d ]*",
                    "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]",
                    "(?:[^\\u0000-\\u001f\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]*",
                    "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd])?",
                    "[\\u0009\\u000a\\u000c\\u000d ]*$",
                );

                let prog_schema = schemars::schema_for!(symbiote_adapter_cli::ProgramName);
                let prog_obj = prog_schema.as_object();
                assert_eq!(
                    prog_obj.and_then(|m| m.get("title")).and_then(serde_json::Value::as_str),
                    Some("ProgramName")
                );
                assert_eq!(
                    prog_obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                    Some("string")
                );
                assert_eq!(
                    prog_obj.and_then(|m| m.get("minLength")).and_then(serde_json::Value::as_u64),
                    Some(1)
                );
                assert_eq!(
                    prog_obj.and_then(|m| m.get("maxLength")).and_then(serde_json::Value::as_u64),
                    Some(256)
                );
                assert_eq!(
                    prog_obj.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                    Some(EXPECTED_PATTERN)
                );

                // Constructor and serde parity witnesses matching the PathText schema pattern.
                let padded = symbiote_adapter_cli::ProgramName::try_new("\t/bin/sh\n".to_owned());
                assert_eq!(
                    padded.as_ref().map(symbiote_adapter_cli::ProgramName::as_str),
                    Ok("/bin/sh")
                );
                let padded_serde =
                    serde_json::from_str::<symbiote_adapter_cli::ProgramName>("\"\\t/bin/sh\\n\"");
                assert_eq!(
                    padded_serde.ok().as_ref().map(symbiote_adapter_cli::ProgramName::as_str),
                    Some("/bin/sh")
                );
                for disallowed in [
                    " \t\n\r\x0c ",
                    "/bin/a\0b",
                    "/bin/a\u{0085}b",
                    "/bin/a\u{009f}b",
                    "/bin/a\u{061c}b",
                    "/bin/a\u{200e}b",
                    "/bin/a\u{2028}b",
                    "/bin/a\u{202e}b",
                    "/bin/a\u{2066}b",
                    "/bin/a\u{fffd}b",
                ] {
                    assert!(
                        symbiote_adapter_cli::ProgramName::try_new(disallowed.to_owned()).is_err(),
                        "{disallowed:?}"
                    );
                    let json = serde_json::to_string(disallowed).expect("json");
                    assert!(
                        serde_json::from_str::<symbiote_adapter_cli::ProgramName>(&json).is_err(),
                        "{disallowed:?}"
                    );
                }
            }
        }
    }
}

mod short_command_arg {
    use core::str::FromStr;

    use symbiote_adapter_cli::{
        CliArg, CommandArg, CommandChar, OutputSchemaPath, ShortCommandArg,
    };

    #[test]
    fn constructs_from_static_domain_path_integers_chars_and_json_quoted_path() {
        let static_short = short_command_arg!("--flag");
        assert_eq!(static_short.as_str(), "--flag");
        assert_eq!(CommandArg::from(static_short.clone()).as_str(), "--flag");
        assert_eq!(static_short.into_command_arg().as_str(), "--flag");

        let cli_arg = CliArg::from_str("--verbose").expect("cli arg");
        assert_eq!(ShortCommandArg::from_domain(&cli_arg).as_str(), "--verbose");

        assert_eq!(ShortCommandArg::from(0_u32).as_str(), "0");
        assert_eq!(ShortCommandArg::from(u32::MAX).as_str(), u32::MAX.to_string());
        assert_eq!(ShortCommandArg::from(99_u64).as_str(), "99");
        assert_eq!(ShortCommandArg::from(u64::MAX).as_str(), u64::MAX.to_string());

        let path = OutputSchemaPath::from_str(r#"/tmp/café "q" \s\n/schema.json"#).expect("path");
        let path_short = ShortCommandArg::from_path_text(&path);
        assert_eq!(path_short.as_str(), path.as_str());
        let from_ref = ShortCommandArg::from(&path);
        assert_eq!(from_ref, path_short);

        let json_quoted = ShortCommandArg::from_json_quoted_path_text(&path);
        let expected_json = serde_json::Value::String(path.as_str().to_owned()).to_string();
        assert_eq!(json_quoted.as_str(), expected_json.as_str());

        let (manual, ok1) =
            ShortCommandArg::empty().try_push_char_within(CommandChar::const_new::<'a'>(), 10);
        let (manual, ok2) = manual.try_push_char_within(CommandChar::const_new::<'é'>(), 10);
        let (manual, ok3) = manual.try_push_char_within(CommandChar::const_new::<'€'>(), 10);
        let (manual, ok4) = manual.try_push_char_within(CommandChar::const_new::<'😀'>(), 10);
        assert!(ok1 && ok2 && ok3 && ok4);
        assert_eq!(manual.as_str(), "aé€😀");
        let (manual, ok5) = manual.try_push_char_within(CommandChar::const_new::<'x'>(), 10);
        let (manual, ok6) = manual.try_push_char_within(CommandChar::const_new::<'x'>(), 2);
        assert!(!ok5 && !ok6);
        assert_eq!(manual.as_str(), "aé€😀");
    }

    mod from_chars_capped {
        use symbiote_adapter_cli::{CommandChar, MAX_SHORT_COMMAND_ARG_BYTES, ShortCommandArg};

        #[test]
        fn collects_whole_utf8_scalars_up_to_cap_and_clamps_to_max_short_bytes() {
            let capped_small = ShortCommandArg::from_chars_capped(
                [
                    CommandChar::const_new::<'a'>(),
                    CommandChar::const_new::<'é'>(),
                    CommandChar::const_new::<'b'>(),
                ],
                2,
            );
            assert_eq!(capped_small.as_str(), "a");

            let capped_exact = ShortCommandArg::from_chars_capped(
                [CommandChar::const_new::<'a'>(), CommandChar::const_new::<'é'>()],
                3,
            );
            assert_eq!(capped_exact.as_str(), "aé");

            let capped_over_limit = ShortCommandArg::from_chars_capped(
                core::iter::repeat_n(
                    CommandChar::const_new::<'x'>(),
                    MAX_SHORT_COMMAND_ARG_BYTES + 8,
                ),
                MAX_SHORT_COMMAND_ARG_BYTES + 8,
            );
            assert_eq!(capped_over_limit.as_str().len(), MAX_SHORT_COMMAND_ARG_BYTES);
        }
    }
}

mod non_zero_exit_code {
    mod const_new {
        use symbiote_adapter_cli::NonZeroExitCode;

        #[test]
        fn constructs_compile_time_non_zero_exit_codes() {
            assert_eq!(NonZeroExitCode::const_new::<1>().as_u8(), 1);
            assert_eq!(NonZeroExitCode::const_new::<7>().as_u8(), 7);
            assert_eq!(NonZeroExitCode::const_new::<255>().as_u8(), 255);
        }
    }
}
