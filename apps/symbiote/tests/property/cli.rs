use proptest::prelude::*;
use symbiote_adapter_cli::{CliProviderKind, OperationalEnvVarName, SecretEnvVarName};
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::SimSeed;

#[cfg(feature = "sim")]
use super::DemoMode;
use super::{
    CliCommand, CliEnvPassthrough, CliParseError, DEFAULT_PLAN_CAPACITY, MAX_PLAN_CAPACITY,
    OutputFormat, PlanCapacity, ProviderChoice, parse_cli_args,
};

mod plan_capacity {
    use super::*;

    mod resolve_fresh {
        use super::*;

        proptest! {
            #[test]
            fn resolves_default_to_constant_and_preserves_explicit(raw in 1u16..=MAX_PLAN_CAPACITY) {
                prop_assert_eq!(
                    PlanCapacity::Default.resolve_fresh(),
                    Capacity::const_new::<DEFAULT_PLAN_CAPACITY>()
                );
                if let Some(cap) = Capacity::try_from_u16(raw) {
                    prop_assert_eq!(PlanCapacity::Explicit(cap).resolve_fresh(), cap);
                }
            }
        }
    }

    mod resolve_resumed {
        use super::*;

        proptest! {
            #[test]
            fn inherits_persisted_on_default_and_checks_exact_equality_on_explicit(
                persisted_raw in 1u16..=MAX_PLAN_CAPACITY,
                requested_raw in 1u16..=MAX_PLAN_CAPACITY,
            ) {
                if let (Some(persisted), Some(requested)) =
                    (Capacity::try_from_u16(persisted_raw), Capacity::try_from_u16(requested_raw))
                {
                    prop_assert_eq!(PlanCapacity::Default.resolve_resumed(persisted), Ok(persisted));
                    if persisted == requested {
                        prop_assert_eq!(
                            PlanCapacity::Explicit(requested).resolve_resumed(persisted),
                            Ok(persisted)
                        );
                    } else {
                        prop_assert_eq!(
                            PlanCapacity::Explicit(requested).resolve_resumed(persisted),
                            Err(requested)
                        );
                    }
                }
            }
        }
    }
}

mod parse_cli_args {
    use super::*;

    proptest! {
        #[test]
        fn names_the_task_timeout_if_no_value_follows(
            next in prop_oneof![
                Just("--json".to_owned()),
                Just("--resume".to_owned()),
                (1u16..=60).prop_map(|minutes| format!("-PT{minutes}M")),
            ],
        ) {
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--task-timeout", next.as_str()]),
                Err(CliParseError::MissingFlagValue("--task-timeout"))
            );
        }

        #[cfg(feature = "sim")]
        #[test]
        fn accepts_only_bounded_whole_seconds_in_task_durations(
            seconds in prop_oneof![0u64..=3_600, 3_601u64..=u64::MAX],
        ) {
            let raw = format!("PT{seconds}S");
            let result = parse_cli_args(["run-plan", "plan.yaml", "--task-timeout", &raw]);
            if (1..=3_600).contains(&seconds) {
                let Ok(CliCommand::RunPlan(opts)) = result else {
                    return Err(TestCaseError::fail("valid duration rejected"));
                };
                prop_assert_eq!(opts.task_timeout.map(|t| u64::from(t.seconds().as_u16())), Some(seconds));
            } else {
                let error = result.expect_err("out of bounds");
                prop_assert!(error.to_string().contains("--task-timeout"));
                prop_assert!(error.to_string().contains("PT20M30S"));
            }
        }

        #[test]
        fn parses_any_valid_demo_and_dst_flag_combinations(
            seed in any::<u64>(),
            chaos in any::<bool>(),
            json in any::<bool>(),
            count in 1u64..=100_000,
        ) {
            let expected_mode = if chaos { DemoMode::Chaos } else { DemoMode::Clean };
            let expected_format = if json { OutputFormat::Json } else { OutputFormat::Text };
            let seed_str = seed.to_string();
            let mut demo_args = vec!["demo".to_owned(), "--seed".to_owned(), seed_str.clone()];
            if chaos {
                demo_args.push("--chaos".to_owned());
            }
            if json {
                demo_args.push("--json".to_owned());
            }
            let parsed_demo = parse_cli_args(&demo_args);
            prop_assert!(matches!(
                parsed_demo,
                Ok(CliCommand::Demo(opts))
                    if opts.seed == SimSeed::new(seed)
                        && opts.mode == expected_mode
                        && opts.format == expected_format
            ));

            let mut dst_args = vec![
                "dst".to_owned(),
                "--start-seed".to_owned(),
                seed_str,
                "--seeds".to_owned(),
                count.to_string(),
            ];
            if json {
                dst_args.push("--json".to_owned());
            }
            let parsed_dst = parse_cli_args(&dst_args);
            prop_assert!(matches!(
                parsed_dst,
                Ok(CliCommand::Dst(opts))
                    if opts.start_seed == SimSeed::new(seed)
                        && opts.seeds.as_u64() == count
                        && opts.format == expected_format
            ));
        }

        #[test]
        fn rejects_any_secret_flag_value_combination(
            prefix in prop_oneof![
                Just("--api-key"),
                Just("--bearer-token"),
                Just("--token"),
                Just("--secret"),
            ],
            val in "[a-zA-Z0-9_-]{4,24}",
            inline_eq in any::<bool>(),
        ) {
            let baseline = CliParseError::SecretFlagForbidden(prefix);
            let res = if inline_eq {
                let flag = format!("{prefix}={val}");
                parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "ship",
                    flag.as_str(),
                ])
            } else {
                parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "ship",
                    prefix,
                    val.as_str(),
                ])
            };
            prop_assert_eq!(res.as_ref().err(), Some(&baseline));
            if let Err(err) = res {
                // Compare byte-for-byte against the value-free baseline so secret
                // payloads can never leak even when `val` shares letters with prose.
                prop_assert_eq!(err.to_string(), baseline.to_string());
                prop_assert_eq!(format!("{err:?}"), format!("{baseline:?}"));
            }
        }

        #[test]
        fn parses_valid_run_invocations_across_all_providers(
            provider_idx in 0usize..3,
            goal in "[a-zA-Z0-9 _.-]{1,64}",
            max_ticks in 1usize..=10_000,
            json in any::<bool>(),
        ) {
            prop_assume!(!goal.trim().is_empty() && !goal.starts_with('-'));
            let provider = ProviderChoice::members()[provider_idx];
            let expected_format = if json { OutputFormat::Json } else { OutputFormat::Text };
            let mut args = vec![
                "run".to_owned(),
                "--provider".to_owned(),
                provider.as_str().to_owned(),
                "--goal".to_owned(),
                goal.clone(),
                "--max-ticks".to_owned(),
                max_ticks.to_string(),
            ];
            if json {
                args.push("--json".to_owned());
            }
            let parsed = parse_cli_args(&args);
            prop_assert!(matches!(
                parsed,
                Ok(CliCommand::Run(opts))
                    if opts.provider == provider
                        && opts.goal.as_str() == goal.trim()
                        && opts.max_ticks.as_usize() == max_ticks
                        && opts.format == expected_format
            ));
        }

        #[test]
        fn rejects_flag_like_values_instead_of_consuming_next_flag(
            flag_idx in 0usize..9,
            next_flag in "-[a-zA-Z0-9-]{1,16}",
        ) {
            const RUN_PLAN_VALUE_FLAGS: [&str; 9] = [
                "--provider",
                "--worker-mode",
                "--model",
                "--capacity",
                "--filter",
                "--state-dir",
                "--max-ticks",
                "--poll-ms",
                "--max-blocked-polls",
            ];
            let flag = RUN_PLAN_VALUE_FLAGS[flag_idx];
            let res = parse_cli_args(["run-plan", "plan.yaml", flag, next_flag.as_str()]);
            prop_assert_eq!(res, Err(CliParseError::MissingFlagValue(flag)));
        }

        #[test]
        fn parses_run_plan_default_and_custom_max_blocked_polls(
            override_polls in prop::option::of(1u32..=crate::cli::MAX_BLOCKED_POLLS),
        ) {
            let mut args = vec!["run-plan".to_owned(), "plan.yaml".to_owned()];
            if let Some(polls) = override_polls {
                args.push("--max-blocked-polls".to_owned());
                args.push(polls.to_string());
            }
            let parsed = parse_cli_args(&args);
            let expected = override_polls.unwrap_or(crate::cli::DEFAULT_MAX_BLOCKED_POLLS);
            let matched = matches!(
                parsed,
                Ok(CliCommand::RunPlan(opts))
                    if opts.max_blocked_polls.as_u32() == expected
            );
            prop_assert!(matched);
        }

        #[test]
        fn parses_run_plan_poll_ms_and_preserves_bounds(poll_ms in 1u64..=60_000) {
            let parsed = parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--poll-ms",
                &poll_ms.to_string(),
            ]);
            let matched = matches!(
                parsed,
                Ok(CliCommand::RunPlan(opts)) if opts.poll_ms.as_u64() == poll_ms
            );
            prop_assert!(matched);
        }

        #[test]
        fn redacts_any_inline_assignment_on_pass_env_flags(
            is_secret_flag in any::<bool>(),
            name in "[A-Z][A-Z0-9_]{2,12}",
            canary in "[a-zA-Z0-9_-]{8,24}",
        ) {
            let flag = if is_secret_flag { "--pass-secret-env" } else { "--pass-env" };
            let inline = format!("{name}={canary}");
            let res = parse_cli_args(["run-plan", "plan.yaml", flag, inline.as_str()]);
            let matched = matches!(
                &res,
                Err(CliParseError::InvalidFlagValue { flag: f, value, .. })
                    if *f == flag && value == "<redacted>"
            );
            prop_assert!(matched);
            if let Err(err) = res {
                let display = err.to_string();
                let debug = format!("{err:?}");
                prop_assert!(!display.contains(&canary));
                prop_assert!(!debug.contains(&canary));
            }
        }
    }
}

mod cli_env_passthrough {
    use super::*;

    proptest! {
        #[test]
        fn preserves_only_declared_vars_and_provider_default_profiles(
            op_ids in prop::collection::vec(0u8..20, 0..=8),
            sec_ids in prop::collection::vec(0u8..12, 0..=6),
            use_codex in any::<bool>(),
        ) {
            let ops: Vec<OperationalEnvVarName> = op_ids
                .iter()
                .filter_map(|id| OperationalEnvVarName::try_new(format!("APP_CFG_{id}")).ok())
                .collect();
            let secs: Vec<SecretEnvVarName> = sec_ids
                .iter()
                .filter_map(|id| SecretEnvVarName::try_new(format!("APP_SECRET_{id}")).ok())
                .collect();
            let provider = if use_codex { CliProviderKind::Codex } else { CliProviderKind::Agy };
            if let Ok(passthrough) = CliEnvPassthrough::try_new(ops.clone(), secs.clone()) {
                let policy = passthrough.for_provider(provider);
                prop_assert_eq!(policy.allows_any_secret(), !secs.is_empty());
                for op in &ops {
                    prop_assert!(policy.allows_env_var(op.as_env_var_name()));
                }
                for sec in &secs {
                    prop_assert!(policy.allows_env_var(sec.as_env_var_name()));
                }
                prop_assert_eq!(policy.profiles(), provider.default_env_policy().profiles());
            }
        }
    }
}

mod requested_output_format_os {
    use super::*;

    proptest! {
        #[test]
        fn returns_json_iff_json_flag_appears_before_double_dash(
            has_json in any::<bool>(),
            after_dd in any::<bool>(),
            goal in "[a-zA-Z0-9][a-zA-Z0-9_-]{0,15}",
        ) {
            let mut args = vec!["run".to_owned(), "--goal".to_owned(), goal];
            if has_json && !after_dd {
                args.push("--json".to_owned());
            }
            if after_dd {
                args.push("--".to_owned());
                if has_json {
                    args.push("--json".to_owned());
                }
            }
            let expected = if has_json && !after_dd {
                OutputFormat::Json
            } else {
                OutputFormat::Text
            };
            prop_assert_eq!(super::super::requested_output_format_os(&args), expected);
        }
    }
}

mod parse_cli_args_liveness_and_build_cache {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_liveness_timeout_and_build_cache_flags(
            secs in 1u16..=3_600,
            mode_idx in 0u8..3,
            dir_slug in "[a-z0-9_-]{1,16}",
        ) {
            let secs_str = secs.to_string();
            let cache_str = match mode_idx {
                0 => "disabled".to_owned(),
                1 => "sccache".to_owned(),
                _ => format!("target-dir:/tmp/{dir_slug}"),
            };
            let parsed = parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--liveness-timeout-secs",
                &secs_str,
                "--build-cache",
                &cache_str,
            ]);
            let is_match = matches!(
                parsed,
                Ok(CliCommand::RunPlan(ref opts))
                    if opts.liveness_timeout_secs.map(symbiote_adapter_cli::LivenessTimeoutSecs::as_u16) == Some(secs)
                        && opts.build_cache.to_string() == cache_str
            );
            prop_assert!(is_match);
        }
    }
}

mod complete_cli_surface {
    use core::str::FromStr;
    use std::ffi::OsString;

    use clap::error::{ContextKind, ContextValue, ErrorKind};
    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        CliExecutionMode, CliProviderKind, OperationalEnvVarName, SecretEnvVarName,
    };
    use symbiote_plan::PlanFilter;

    use super::super::{
        CatalogMode, CliCommand, CliEnvPassthrough, CliParseError, CliProviderChoice,
        DEFAULT_DST_SEEDS, DEFAULT_PLAN_CAPACITY, DEFAULT_SEED, ExecutionMode, MAX_BLOCKED_POLLS,
        MAX_PLAN_CAPACITY, MaxBlockedPolls, MaxTicks, OutputFormat, PlanCapacity, PlanFilterMode,
        PollIntervalMs, ProviderChoice, ReconcileTarget, ResumeMode, SeedCount,
        bound_cli_info_text, canonical_flag_name, map_clap_error, parse_cli_args,
        parse_cli_args_os, preceding_value_flag, requested_output_format_os, try_cli_info_text,
        usage_text, value_flag_missing_before_flag_token, value_taking_flag_name,
    };
    #[cfg(feature = "sim")]
    use super::super::{DemoOptions, DstOptions};
    use crate::plan_runner::MAX_GATE_COMMANDS;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn domain_accessors_defaults_and_enum_mappings_preserve_contracts(
            poll_raw in 1u16..=60_000,
            blocked_raw in 1u32..=MAX_BLOCKED_POLLS,
            seeds_raw in 1u32..=100_000,
            ticks_raw in 1usize..=10_000,
            over_ticks in 10_001usize..=100_000,
        ) {
            // CliProviderChoice conversions
            prop_assert_eq!(CliProviderChoice::Agy.to_cli_provider_kind(), CliProviderKind::Agy);
            prop_assert_eq!(CliProviderChoice::Codex.to_cli_provider_kind(), CliProviderKind::Codex);
            prop_assert_eq!(CliProviderChoice::Agy.to_provider_choice(), ProviderChoice::Agy);
            prop_assert_eq!(CliProviderChoice::Codex.to_provider_choice(), ProviderChoice::Codex);

            // PlanFilterMode conversions
            prop_assert_eq!(PlanFilterMode::Runnable.to_plan_filter(), PlanFilter::Runnable);
            prop_assert_eq!(PlanFilterMode::All.to_plan_filter(), PlanFilter::All);
            prop_assert_eq!(PlanFilterMode::Pending.to_plan_filter(), PlanFilter::PendingOnly);

            // Domain accessors & out-of-range rejections
            if let Ok(poll) = PollIntervalMs::from_str(&poll_raw.to_string()) {
                prop_assert_eq!(poll.as_u16(), poll_raw);
                prop_assert_eq!(poll.as_u64(), u64::from(poll_raw));
            }
            if let Ok(blocked) = MaxBlockedPolls::from_str(&blocked_raw.to_string()) {
                prop_assert_eq!(blocked.as_u32(), blocked_raw);
                prop_assert_eq!(blocked.as_usize(), blocked_raw as usize);
            }
            if let Ok(seeds) = SeedCount::from_str(&seeds_raw.to_string()) {
                prop_assert_eq!(seeds.as_u32(), seeds_raw);
                prop_assert_eq!(seeds.as_u64(), u64::from(seeds_raw));
            }
            if let Some(ticks) = MaxTicks::try_from_usize(ticks_raw) {
                prop_assert_eq!(ticks.as_u16() as usize, ticks_raw);
                prop_assert_eq!(ticks.as_usize(), ticks_raw);
            }
            prop_assert_eq!(MaxTicks::try_from_usize(0), None);
            prop_assert_eq!(MaxTicks::try_from_usize(over_ticks), None);
            prop_assert_eq!(MaxTicks::try_from_usize(usize::from(u16::MAX) + 1), None);

            // Defaults & CliEnvPassthrough accessors
            #[cfg(feature = "sim")]
            {
                let d_demo = DemoOptions::default();
                prop_assert_eq!(d_demo.seed.as_u64(), DEFAULT_SEED);
                let d_dst = DstOptions::default();
                prop_assert_eq!(d_dst.start_seed.as_u64(), DEFAULT_SEED);
                prop_assert_eq!(d_dst.seeds.as_u32(), DEFAULT_DST_SEEDS);
            }
            prop_assert_eq!(PlanCapacity::default(), PlanCapacity::Default);
            prop_assert_eq!(PlanCapacity::default().resolve_fresh().as_u16(), DEFAULT_PLAN_CAPACITY);

            let empty_pass = CliEnvPassthrough::empty();
            prop_assert!(empty_pass.is_empty());
            prop_assert!(empty_pass.operational_vars().is_empty());
            prop_assert!(empty_pass.secret_vars().is_empty());

            if let (Ok(op), Ok(sec)) = (
                OperationalEnvVarName::try_new("MY_OP"),
                SecretEnvVarName::try_new("MY_SECRET"),
            ) {
                if let Ok(only_op) = CliEnvPassthrough::try_new(vec![op.clone()], Vec::new()) {
                    prop_assert!(!only_op.is_empty());
                    prop_assert_eq!(only_op.operational_vars(), &[op]);
                    prop_assert!(only_op.secret_vars().is_empty());
                }
                if let Ok(only_sec) = CliEnvPassthrough::try_new(Vec::new(), vec![sec.clone()]) {
                    prop_assert!(!only_sec.is_empty());
                    prop_assert!(only_sec.operational_vars().is_empty());
                    prop_assert_eq!(only_sec.secret_vars(), &[sec]);
                }
            }

            prop_assert!(usage_text().contains("Usage: sym"));
        }

        #[test]
        fn parses_and_rejects_every_subcommand_flag_and_conflict(
            cap_raw in 1u16..=MAX_PLAN_CAPACITY,
            tries_raw in 1u8..=8,
            job_raw in 1u64..=10_000,
            use_json in any::<bool>(),
            filter_idx in 0usize..3,
            catalog_idx in 0usize..2,
        ) {
            let filter = PlanFilterMode::members()[filter_idx];
            let catalog = CatalogMode::members()[catalog_idx];

            // Schema, help, version, missing/unknown subcommand, unknown flag, unexpected arg, duplicate flag
            prop_assert_eq!(parse_cli_args(["schema"]), Ok(CliCommand::Schema));
            prop_assert!(matches!(parse_cli_args(["--help"]), Ok(CliCommand::Help(_))));
            prop_assert!(matches!(parse_cli_args(["--version"]), Ok(CliCommand::Version(_))));
            prop_assert_eq!(parse_cli_args(Vec::<String>::new()), Err(CliParseError::MissingSubcommand));
            prop_assert!(matches!(parse_cli_args(["bogus"]), Err(CliParseError::UnknownSubcommand(_))));
            prop_assert!(matches!(parse_cli_args(["schema", "--bogus"]), Err(CliParseError::UnknownFlag(_))));
            prop_assert!(matches!(parse_cli_args(["schema", "extra"]), Err(CliParseError::UnexpectedArgument(_))));
            prop_assert!(matches!(
                parse_cli_args(["status", "dir1", "--json", "--json"]),
                Err(CliParseError::DuplicateFlag("--json"))
            ));

            // Demo & Dst validation errors
            #[cfg(feature = "sim")]
            {
                prop_assert!(matches!(parse_cli_args(["demo"]), Ok(CliCommand::Demo(_))));
                prop_assert!(matches!(parse_cli_args(["dst"]), Ok(CliCommand::Dst(_))));
                let bad_seed = matches!(
                    parse_cli_args(["demo", "--seed", "not-a-num"]),
                    Err(CliParseError::InvalidFlagValue { flag: "--seed", .. })
                );
                prop_assert!(bad_seed);
                let bad_seeds = matches!(
                    parse_cli_args(["dst", "--seeds", "0"]),
                    Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
                );
                prop_assert!(bad_seeds);
            }

            // Run: valid flags, invalid values, provider-incompatible flags, too many env vars
            prop_assert!(matches!(
                parse_cli_args([
                    "run", "--provider", "agy", "--goal", "ship", "--model", "m-1",
                    "--worker-mode", "workspace-write", "--pass-env", "FOO_VAR",
                    "--pass-secret-env", "MY_TOKEN",
                ]),
                Ok(CliCommand::Run(ref o)) if o.worker_mode == CliExecutionMode::WorkspaceWrite
            ));
            prop_assert!(matches!(
                parse_cli_args([
                    "run", "--provider", "openresponses", "--goal", "ship",
                    "--base-url", "https://api.example.com/v1",
                ]),
                Ok(CliCommand::Run(_))
            ));
            for bad_args in [
                vec!["run", "--provider", "bad", "--goal", "g"],
                vec!["run", "--provider", "agy", "--goal", "   "],
                vec!["run", "--provider", "agy", "--goal", "g", "--model", "   "],
                vec!["run", "--provider", "openresponses", "--goal", "g", "--base-url", "not-a-url"],
                vec!["run", "--provider", "agy", "--goal", "g", "--worker-mode", "bad"],
                vec!["run", "--provider", "agy", "--goal", "g", "--pass-env", "123BAD"],
                vec!["run", "--provider", "agy", "--goal", "g", "--pass-secret-env", "123BAD"],
                vec!["run", "--provider", "agy", "--goal", "g", "--max-ticks", "0"],
            ] {
                let is_invalid = matches!(
                    parse_cli_args(bad_args),
                    Err(CliParseError::InvalidFlagValue { .. })
                );
                prop_assert!(is_invalid);
            }
            prop_assert_eq!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "g", "--base-url", "https://a.example/v1"]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--base-url",
                    provider: ProviderChoice::Agy,
                })
            );
            prop_assert_eq!(
                parse_cli_args(["run", "--provider", "openresponses", "--goal", "g", "--worker-mode", "read-only"]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--worker-mode",
                    provider: ProviderChoice::OpenResponses,
                })
            );
            prop_assert_eq!(
                parse_cli_args(["run", "--provider", "openresponses", "--goal", "g", "--pass-env", "FOO"]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--pass-env",
                    provider: ProviderChoice::OpenResponses,
                })
            );
            prop_assert_eq!(
                parse_cli_args(["run", "--provider", "openresponses", "--goal", "g", "--pass-secret-env", "BAR"]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--pass-secret-env",
                    provider: ProviderChoice::OpenResponses,
                })
            );

            // Too many --pass-env (>32) and --pass-secret-env (>16)
            let mut too_many_op = vec!["run".to_owned(), "--provider".to_owned(), "agy".to_owned(), "--goal".to_owned(), "g".to_owned()];
            for i in 0..33 {
                too_many_op.push("--pass-env".to_owned());
                too_many_op.push(format!("OP_VAR_{i}"));
            }
            let op_err = matches!(
                parse_cli_args(&too_many_op),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-env", .. })
            );
            prop_assert!(op_err);
            let mut too_many_sec = vec!["run".to_owned(), "--provider".to_owned(), "agy".to_owned(), "--goal".to_owned(), "g".to_owned()];
            for i in 0..17 {
                too_many_sec.push("--pass-secret-env".to_owned());
                too_many_sec.push(format!("SEC_VAR_{i}"));
            }
            let sec_err = matches!(
                parse_cli_args(&too_many_sec),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-secret-env", .. })
            );
            prop_assert!(sec_err);

            // RunPlan: valid options with gate-cmd, gate-spec, resume, dry-run, filter, catalog, capacity
            let mut rp_args = vec![
                "run-plan".to_owned(),
                "plan.yaml".to_owned(),
                "--provider".to_owned(),
                "codex".to_owned(),
                "--capacity".to_owned(),
                cap_raw.to_string(),
                "--filter".to_owned(),
                filter.as_str().to_owned(),
                "--catalog".to_owned(),
                catalog.as_str().to_owned(),
                "--state-dir".to_owned(),
                ".sym".to_owned(),
                "--resume".to_owned(),
                "--gate-cmd".to_owned(),
                "cargo test".to_owned(),
                "--max-task-tries".to_owned(),
                tries_raw.to_string(),
            ];
            if use_json {
                rp_args.push("--json".to_owned());
            }
            let rp_ok = parse_cli_args(&rp_args);
            let rp_matched = matches!(
                rp_ok,
                Ok(CliCommand::RunPlan(ref o))
                    if o.resume == ResumeMode::Resume
                        && o.execution_mode == ExecutionMode::Execute
                        && o.filter == filter
                        && o.catalog == catalog
                        && o.gate_config.is_some()
            );
            prop_assert!(rp_matched);

            let rp_spec = parse_cli_args([
                "run-plan", "plan.yaml", "--dry-run", "--gate-spec", "gates.json",
                "--max-task-tries", &tries_raw.to_string(),
            ]);
            prop_assert!(matches!(rp_spec, Ok(CliCommand::RunPlan(ref o)) if o.execution_mode == ExecutionMode::DryRun && o.gate_config.is_some()));

            // RunPlan conflicts & invalid values
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--resume", "--dry-run"]),
                Err(CliParseError::ConflictingFlags { first: "--resume", second: "--dry-run" })
            );
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--dry-run", "--state-dir", ".sym"]),
                Err(CliParseError::ConflictingFlags { first: "--dry-run", second: "--state-dir" })
            );
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--catalog", "starter", "--worker-mode", "workspace-write"]),
                Err(CliParseError::ConflictingFlags { first: "--catalog", second: "--worker-mode" })
            );
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--resume"]),
                Err(CliParseError::MissingRequiredFlag("--state-dir"))
            );
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--gate-cmd", "echo ok", "--gate-spec", "g.json"]),
                Err(CliParseError::ConflictingFlags { first: "--gate-cmd", second: "--gate-spec" })
            );
            prop_assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--max-task-tries", "2"]),
                Err(CliParseError::MissingRequiredFlag("--gate-cmd or --gate-spec"))
            );
            let mut too_many_gates = vec!["run-plan".to_owned(), "plan.yaml".to_owned()];
            for i in 0..=MAX_GATE_COMMANDS {
                too_many_gates.push("--gate-cmd".to_owned());
                too_many_gates.push(format!("cmd-{i}"));
            }
            let gate_err = matches!(
                parse_cli_args(&too_many_gates),
                Err(CliParseError::InvalidFlagValue { flag: "--gate-cmd", .. })
            );
            prop_assert!(gate_err);
            let mut rp_too_many_op = vec!["run-plan".to_owned(), "plan.yaml".to_owned()];
            for i in 0..33 {
                rp_too_many_op.push("--pass-env".to_owned());
                rp_too_many_op.push(format!("RP_OP_{i}"));
            }
            let rp_op_err = matches!(
                parse_cli_args(&rp_too_many_op),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-env", .. })
            );
            prop_assert!(rp_op_err);
            for bad_rp in [
                vec!["run-plan", "   "],
                vec!["run-plan", "plan.yaml", "--provider", "openresponses"],
                vec!["run-plan", "plan.yaml", "--capacity", "0"],
                vec!["run-plan", "plan.yaml", "--capacity", "65"],
                vec!["run-plan", "plan.yaml", "--capacity", "abc"],
                vec!["run-plan", "plan.yaml", "--filter", "bad"],
                vec!["run-plan", "plan.yaml", "--catalog", "bad"],
                vec!["run-plan", "plan.yaml", "--state-dir", "   "],
                vec!["run-plan", "plan.yaml", "--poll-ms", "0"],
                vec!["run-plan", "plan.yaml", "--max-blocked-polls", "0"],
                vec!["run-plan", "plan.yaml", "--liveness-timeout-secs", "0"],
                vec!["run-plan", "plan.yaml", "--build-cache", "bad"],
                vec!["run-plan", "plan.yaml", "--gate-cmd", "   "],
                vec!["run-plan", "plan.yaml", "--gate-spec", "   "],
                vec!["run-plan", "plan.yaml", "--gate-cmd", "ok", "--max-task-tries", "0"],
            ] {
                let is_inv = matches!(parse_cli_args(bad_rp), Err(CliParseError::InvalidFlagValue { .. }));
                prop_assert!(is_inv);
            }
            prop_assert_eq!(
                parse_cli_args(["run-plan"]),
                Err(CliParseError::MissingPositionalArgument("<plan.yaml>"))
            );

            // Status & Reconcile
            let mut st_args = vec!["status".to_owned(), ".sym".to_owned()];
            if use_json {
                st_args.push("--json".to_owned());
            }
            let st_ok = parse_cli_args(&st_args);
            let expected_fmt = if use_json { OutputFormat::Json } else { OutputFormat::Text };
            prop_assert!(matches!(st_ok, Ok(CliCommand::Status(ref o)) if o.format == expected_fmt));
            prop_assert_eq!(
                parse_cli_args(["status"]),
                Err(CliParseError::MissingPositionalArgument("<state-dir>"))
            );

            let mut rec_job = vec![
                "reconcile".to_owned(), "--state-dir".to_owned(), ".sym".to_owned(),
                "--job".to_owned(), job_raw.to_string(),
                "--evidence".to_owned(), "verified dead".to_owned(),
            ];
            if use_json {
                rec_job.push("--json".to_owned());
            }
            prop_assert!(matches!(
                parse_cli_args(&rec_job),
                Ok(CliCommand::Reconcile(ref o))
                    if matches!(o.target, ReconcileTarget::Job(j) if j.as_u64() == job_raw)
                        && o.format == expected_fmt
            ));
            prop_assert!(matches!(
                parse_cli_args(["reconcile", "--state-dir", ".sym", "--all", "--evidence", "verified"]),
                Ok(CliCommand::Reconcile(ref o)) if o.target == ReconcileTarget::All
            ));
            prop_assert_eq!(
                parse_cli_args(["reconcile", "--state-dir", ".sym", "--evidence", "verified"]),
                Err(CliParseError::MissingRequiredFlag("--job or --all"))
            );
            prop_assert_eq!(
                parse_cli_args(["reconcile", "--state-dir", ".sym", "--job", "1", "--all", "--evidence", "verified"]),
                Err(CliParseError::ConflictingFlags { first: "--job", second: "--all" })
            );
            let bad_job = matches!(
                parse_cli_args(["reconcile", "--state-dir", ".sym", "--job", "0", "--evidence", "verified"]),
                Err(CliParseError::InvalidFlagValue { flag: "--job", .. })
            );
            prop_assert!(bad_job);
            let bad_ev = matches!(
                parse_cli_args(["reconcile", "--state-dir", ".sym", "--all", "--evidence", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--evidence", .. })
            );
            prop_assert!(bad_ev);

            // Watch subcommand parsing (defaults, bounded, once, conflict, invalid values)
            let mut watch_args = vec![
                "watch".to_owned(),
                "--ref".to_owned(),
                "main".to_owned(),
                "--repo".to_owned(),
                ".".to_owned(),
                "--scratch-dir".to_owned(),
                "/tmp/w".to_owned(),
                "--signal-log".to_owned(),
                "/tmp/w.jsonl".to_owned(),
                "--poll-ms".to_owned(),
                "100".to_owned(),
                "--pass-budget-secs".to_owned(),
                "60".to_owned(),
                "--dst-seeds".to_owned(),
                "5".to_owned(),
                "--max-passes".to_owned(),
                "4".to_owned(),
                "--cov-probe-every".to_owned(),
                "2".to_owned(),
                "--mutants-probe-every".to_owned(),
                "3".to_owned(),
                "--max-window-budget-ms".to_owned(),
                "5000".to_owned(),
            ];
            if use_json {
                watch_args.push("--once".to_owned());
                watch_args.push("--json".to_owned());
            } else {
                watch_args.push("--continuous".to_owned());
                watch_args.push("--max-cycles".to_owned());
                watch_args.push("2".to_owned());
            }
            prop_assert!(matches!(
                parse_cli_args(&watch_args),
                Ok(CliCommand::Watch(ref o)) if o.format == expected_fmt
            ));
            prop_assert!(matches!(
                parse_cli_args(["watch"]),
                Ok(CliCommand::Watch(ref o))
                    if o.cycle_limit == crate::WatchCycleLimit::UntilInterrupted
            ));
            prop_assert_eq!(
                parse_cli_args(["watch", "--once", "--max-cycles", "1"]),
                Err(CliParseError::ConflictingFlags { first: "--once", second: "--max-cycles" })
            );
            prop_assert_eq!(
                parse_cli_args(["watch", "--once", "--continuous"]),
                Err(CliParseError::ConflictingFlags { first: "--once", second: "--continuous" })
            );
            prop_assert!(parse_cli_args(["watch", "--ref", "a..b"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--repo", ""]).is_err());
            prop_assert!(parse_cli_args(["watch", "--scratch-dir", ""]).is_err());
            prop_assert!(parse_cli_args(["watch", "--signal-log", ""]).is_err());
            prop_assert!(parse_cli_args(["watch", "--pass-budget-secs", "0"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--dst-seeds", "0"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--max-passes", "5"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--max-cycles", "0"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--cov-probe-every", "0"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--mutants-probe-every", "0"]).is_err());
            prop_assert!(parse_cli_args(["watch", "--max-window-budget-ms", "0"]).is_err());

            // Non-UTF-8 OS args
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                let bad_utf8 = OsString::from_vec(vec![b'a', 0xff]);
                prop_assert_eq!(
                    parse_cli_args_os([OsString::from("schema"), bad_utf8]),
                    Err(CliParseError::InvalidUtf8Argument)
                );
                let mut secret_bytes = b"--api-key=".to_vec();
                secret_bytes.push(0xff);
                prop_assert_eq!(
                    parse_cli_args_os([OsString::from_vec(secret_bytes)]),
                    Err(CliParseError::SecretFlagForbidden("--api-key"))
                );
            }
        }

        #[test]
        fn helper_scanners_canonicalizers_and_clap_error_mapping_cover_every_branch(
            extra_len in 16_385usize..16_500,
        ) {
            // bound_cli_info_text & try_cli_info_text
            prop_assert_eq!(
                bound_cli_info_text(String::new()).ok().map(|t| t.as_str().to_owned()),
                Some(usage_text().to_owned())
            );
            prop_assert_eq!(
                bound_cli_info_text("a".repeat(extra_len)).ok().map(|t| t.as_str().len()),
                Some(16_384)
            );
            prop_assert!(matches!(
                try_cli_info_text(String::new()),
                Err(CliParseError::UnexpectedArgument(_))
            ));

            // canonical_flag_name & value_taking_flag_name across all flags
            let all_flags = [
                #[cfg(feature = "sim")]
                "--seed",
                #[cfg(feature = "sim")]
                "--chaos",
                "--json",
                #[cfg(feature = "sim")]
                "--start-seed",
                #[cfg(feature = "sim")]
                "--seeds",
                "--provider",
                "--goal",
                "--model",
                "--base-url",
                "--worker-mode",
                "--pass-env",
                "--pass-secret-env",
                "--max-ticks",
                "--capacity",
                "--filter",
                "--catalog",
                "--state-dir",
                "--resume",
                "--dry-run",
                "--poll-ms",
                "--max-blocked-polls",
                "--task-timeout",
                "--liveness-timeout-secs",
                "--build-cache",
                "--gate-cmd",
                "--gate-spec",
                "--max-task-tries",
                "--job",
                "--all",
                "--evidence",
                "--ref",
                "--repo",
                "--scratch-dir",
                "--signal-log",
                "--pass-budget-secs",
                "--dst-seeds",
                "--max-passes",
                "--continuous",
                "--cov-probe-every",
                "--mutants-probe-every",
                "--max-window-budget-ms",
                "--once",
                "--max-cycles",
                "<plan.yaml>",
                "<state-dir>",
            ];
            for f in all_flags {
                prop_assert_eq!(canonical_flag_name(f), f);
                let _ = value_taking_flag_name(f);
            }
            prop_assert_eq!(canonical_flag_name("--unrecognized"), "<argument>");
            prop_assert_eq!(value_taking_flag_name("--unrecognized"), None);

            // preceding_value_flag & value_flag_missing_before_flag_token
            let argv_dd = vec!["sym".to_owned(), "--".to_owned(), "--max-ticks".to_owned(), "-x".to_owned()];
            prop_assert_eq!(preceding_value_flag(&argv_dd, "-x"), None);
            prop_assert_eq!(value_flag_missing_before_flag_token(&argv_dd), None);
            let argv_cluster = vec!["sym".to_owned(), "--max-ticks".to_owned(), "-xyz".to_owned()];
            prop_assert_eq!(preceding_value_flag(&argv_cluster, "-y"), Some("--max-ticks"));
            prop_assert_eq!(preceding_value_flag(&argv_cluster, "-q"), None);
            prop_assert_eq!(preceding_value_flag(&argv_cluster, "-xy"), None);
            let argv_long = vec!["sym".to_owned(), "--max-ticks".to_owned(), "--other".to_owned()];
            prop_assert_eq!(preceding_value_flag(&argv_long, "-x"), None);
            prop_assert_eq!(preceding_value_flag(&argv_long, "--other"), Some("--max-ticks"));
            let argv_plain = vec!["sym".to_owned(), "--max-ticks".to_owned(), "plain".to_owned()];
            prop_assert_eq!(preceding_value_flag(&argv_plain, "-x"), None);
            prop_assert_eq!(preceding_value_flag(&argv_plain, "plain"), Some("--max-ticks"));
            prop_assert_eq!(value_flag_missing_before_flag_token(&argv_plain), None);

            // Direct map_clap_error variants
            let mut too_many_val = clap::Error::new(ErrorKind::TooManyValues);
            too_many_val.insert(ContextKind::InvalidValue, ContextValue::String("extra".to_owned()));
            prop_assert_eq!(
                map_clap_error(&too_many_val, &[]),
                Err(CliParseError::UnexpectedArgument("extra".to_owned()))
            );
            let mut too_many_arg = clap::Error::new(ErrorKind::TooManyValues);
            too_many_arg.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
            prop_assert_eq!(
                map_clap_error(&too_many_arg, &[]),
                Err(CliParseError::UnexpectedArgument("--max-ticks".to_owned()))
            );

            let mut inv_none = clap::Error::new(ErrorKind::InvalidValue);
            inv_none.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
            prop_assert_eq!(
                map_clap_error(&inv_none, &[]),
                Err(CliParseError::MissingFlagValue("--max-ticks"))
            );
            let mut inv_empty = clap::Error::new(ErrorKind::InvalidValue);
            inv_empty.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
            inv_empty.insert(ContextKind::InvalidValue, ContextValue::String(String::new()));
            prop_assert_eq!(
                map_clap_error(&inv_empty, &[]),
                Err(CliParseError::MissingFlagValue("--max-ticks"))
            );
            let mut inv_some = clap::Error::new(ErrorKind::InvalidValue);
            inv_some.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
            inv_some.insert(ContextKind::InvalidValue, ContextValue::String("nope".to_owned()));
            let inv_some_ok = matches!(
                map_clap_error(&inv_some, &[]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", value, .. }) if value == "nope"
            );
            prop_assert!(inv_some_ok);
            let mut inv_redacted = clap::Error::new(ErrorKind::InvalidValue);
            inv_redacted.insert(ContextKind::InvalidArg, ContextValue::String("--pass-secret-env".to_owned()));
            inv_redacted.insert(ContextKind::InvalidValue, ContextValue::String("A=SECRET".to_owned()));
            let inv_red_ok = matches!(
                map_clap_error(&inv_redacted, &[]),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-secret-env", value, .. }) if value == "<redacted>"
            );
            prop_assert!(inv_red_ok);

            let mut val_no_src = clap::Error::new(ErrorKind::ValueValidation);
            val_no_src.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
            val_no_src.insert(ContextKind::InvalidValue, ContextValue::String("bad".to_owned()));
            let val_no_src_ok = matches!(
                map_clap_error(&val_no_src, &[]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", value, .. }) if value == "bad"
            );
            prop_assert!(val_no_src_ok);
            let mut val_redacted = clap::Error::new(ErrorKind::ValueValidation);
            val_redacted.insert(ContextKind::InvalidArg, ContextValue::String("--pass-env".to_owned()));
            val_redacted.insert(ContextKind::InvalidValue, ContextValue::String("K=V".to_owned()));
            let val_red_ok = matches!(
                map_clap_error(&val_redacted, &[]),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-env", value, .. }) if value == "<redacted>"
            );
            prop_assert!(val_red_ok);

            let mut missing_str = clap::Error::new(ErrorKind::MissingRequiredArgument);
            missing_str.insert(ContextKind::InvalidArg, ContextValue::String("--goal".to_owned()));
            prop_assert_eq!(
                map_clap_error(&missing_str, &[]),
                Err(CliParseError::MissingRequiredFlag("--goal"))
            );
            let missing_empty = clap::Error::new(ErrorKind::MissingRequiredArgument);
            prop_assert_eq!(
                map_clap_error(&missing_empty, &[]),
                Err(CliParseError::MissingRequiredFlag("<argument>"))
            );

            let fallback = clap::Error::raw(ErrorKind::Io, "clap io");
            prop_assert!(matches!(
                map_clap_error(&fallback, &[]),
                Err(CliParseError::UnexpectedArgument(_))
            ));

            let argv_help = vec!["sym".to_owned(), "run".to_owned(), "--max-ticks".to_owned(), "--help".to_owned()];
            prop_assert_eq!(
                map_clap_error(&clap::Error::new(ErrorKind::DisplayHelp), &argv_help),
                Err(CliParseError::MissingFlagValue("--max-ticks"))
            );
            let argv_ver = vec!["sym".to_owned(), "run".to_owned(), "--max-ticks".to_owned(), "--version".to_owned()];
            prop_assert_eq!(
                map_clap_error(&clap::Error::new(ErrorKind::DisplayVersion), &argv_ver),
                Err(CliParseError::MissingFlagValue("--max-ticks"))
            );

            // requested_output_format_os: --json directly after a value-taking flag starts with '-'
            prop_assert_eq!(
                requested_output_format_os(["run", "--goal", "--json"]),
                OutputFormat::Json
            );
            for flag in ["--pack", "--rev", "--stratum", "--output-log", "--preferences"] {
                prop_assert_eq!(
                    requested_output_format_os(["review", flag, "--json"]),
                    OutputFormat::Json
                );
                prop_assert_eq!(
                    requested_output_format_os(["review", flag, "val"]),
                    OutputFormat::Text
                );
            }
            for stratum in ["L1", "L2", "L3", "L4"] {
                let parsed_text = parse_cli_args([
                    "review",
                    "--pack",
                    "packs/babl-f.pack.yaml",
                    "--rev",
                    "main..HEAD",
                    "--stratum",
                    stratum,
                ]);
                prop_assert!(matches!(
                    parsed_text,
                    Ok(CliCommand::Review(ref o)) if o.format == OutputFormat::Text
                ));
                let parsed_json = parse_cli_args([
                    "review",
                    "--pack",
                    "packs/babl-f.pack.yaml",
                    "--rev",
                    "main..HEAD",
                    "--stratum",
                    stratum,
                    "--output-log",
                    "signals.jsonl",
                    "--preferences",
                    "spec/PREFERENCES.md",
                    "--json",
                ]);
                prop_assert!(matches!(
                    parsed_json,
                    Ok(CliCommand::Review(ref o))
                        if o.format == OutputFormat::Json
                            && o.output_log.is_some()
                            && o.preferences.is_some()
                ));
            }
            let bad_pack = matches!(
                parse_cli_args(["review", "--pack", " ", "--rev", "main..HEAD", "--stratum", "L1"]),
                Err(CliParseError::InvalidFlagValue { flag: "--pack", .. })
            );
            prop_assert!(bad_pack);
            let bad_rev = matches!(
                parse_cli_args(["review", "--pack", "p.yaml", "--rev", "bad", "--stratum", "L1"]),
                Err(CliParseError::InvalidFlagValue { flag: "--rev", .. })
            );
            prop_assert!(bad_rev);
            let bad_stratum = matches!(
                parse_cli_args([
                    "review", "--pack", "p.yaml", "--rev", "main..HEAD", "--stratum", "L9"
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--stratum", .. })
            );
            prop_assert!(bad_stratum);
            let bad_log = matches!(
                parse_cli_args([
                    "review",
                    "--pack",
                    "p.yaml",
                    "--rev",
                    "main..HEAD",
                    "--stratum",
                    "L1",
                    "--output-log",
                    " ",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--output-log", .. })
            );
            prop_assert!(bad_log);
            let bad_pref = matches!(
                parse_cli_args([
                    "review",
                    "--pack",
                    "p.yaml",
                    "--rev",
                    "main..HEAD",
                    "--stratum",
                    "L1",
                    "--preferences",
                    " ",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--preferences", .. })
            );
            prop_assert!(bad_pref);
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                let non_utf8 = OsString::from_vec(vec![b'x', 0xff]);
                prop_assert_eq!(
                    requested_output_format_os([OsString::from("run"), non_utf8]),
                    OutputFormat::Text
                );
            }

            // Cover babl-f subcommand parsing, value parsers, and flag-group validation
            let rep_default = matches!(
                parse_cli_args(["babl-f", "report", "--repo", "/tmp/r"]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Report(ref o)))
                    if o.signal_log.is_none() && o.repo_path.as_str() == "/tmp/r"
            );
            prop_assert!(rep_default);
            let rep_ok = matches!(
                parse_cli_args(["babl-f", "report", "--signal-log", "s.jsonl", "--json"]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Report(ref o)))
                    if o.format == OutputFormat::Json
            );
            prop_assert!(rep_ok);
            let rep_txt = matches!(
                parse_cli_args(["babl-f", "report", "--signal-log", "s.jsonl"]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Report(ref o)))
                    if o.format == OutputFormat::Text
            );
            prop_assert!(rep_txt);
            let prop_rec = matches!(
                parse_cli_args([
                    "babl-f",
                    "propose",
                    "--signal-log",
                    "s.jsonl",
                    "--commit",
                    "0123456789abcdef0123456789abcdef01234567",
                    "--record",
                    "--json",
                ]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Propose(ref o)))
                    if o.record_mode == symbiote_babl_runner::babl_f::BablFRecordMode::AppendToLog
                        && o.format == OutputFormat::Json
            );
            prop_assert!(prop_rec);
            let prop_default = matches!(
                parse_cli_args(["babl-f", "propose"]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Propose(ref o)))
                    if o.signal_log.is_none()
            );
            prop_assert!(prop_default);
            let prop_dry = matches!(
                parse_cli_args(["babl-f", "propose", "--signal-log", "s.jsonl"]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Propose(ref o)))
                    if o.record_mode == symbiote_babl_runner::babl_f::BablFRecordMode::DryRun
                        && o.format == OutputFormat::Text
            );
            prop_assert!(prop_dry);
            let dec_full = matches!(
                parse_cli_args([
                    "babl-f",
                    "decide",
                    "--signal-log",
                    "s.jsonl",
                    "--target",
                    "13:1",
                    "--verdict",
                    "accept",
                    "--rationale",
                    "ok",
                    "--supersedes",
                    "local:old",
                    "--winning-rule",
                    "local:a",
                    "--yielding-rule",
                    "local:b",
                    "--trade-off-why",
                    "why",
                    "--trade-off-context",
                    "ctx",
                    "--replacement-layer",
                    "boundary_proof",
                    "--retired-layer",
                    "guidance",
                    "--mutants-tested",
                    "2",
                    "--mutants-killed",
                    "2",
                    "--json",
                ]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Decide(ref o)))
                    if o.format == OutputFormat::Json
                        && o.trade_off.is_some()
                        && o.retirement_gate.is_some()
            );
            prop_assert!(dec_full);
            let dec_default = matches!(
                parse_cli_args([
                    "babl-f", "decide", "--target", "13:1", "--verdict", "defer",
                    "--rationale", "later",
                ]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Decide(ref o)))
                    if o.signal_log.is_none()
            );
            prop_assert!(dec_default);
            let dec_min = matches!(
                parse_cli_args([
                    "babl-f", "decide", "--signal-log", "s.jsonl", "--target", "13:1",
                    "--verdict", "defer", "--rationale", "later",
                ]),
                Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Decide(ref o)))
                    if o.format == OutputFormat::Text
                        && o.trade_off.is_none()
                        && o.retirement_gate.is_none()
            );
            prop_assert!(dec_min);
            for (extra, missing) in [
                (
                    vec!["--yielding-rule", "local:b", "--trade-off-why", "w", "--trade-off-context", "c"],
                    "--winning-rule",
                ),
                (
                    vec!["--winning-rule", "local:a", "--trade-off-why", "w", "--trade-off-context", "c"],
                    "--yielding-rule",
                ),
                (
                    vec!["--winning-rule", "local:a", "--yielding-rule", "local:b", "--trade-off-context", "c"],
                    "--trade-off-why",
                ),
                (
                    vec!["--winning-rule", "local:a", "--yielding-rule", "local:b", "--trade-off-why", "w"],
                    "--trade-off-context",
                ),
                (
                    vec!["--retired-layer", "guidance", "--mutants-tested", "2", "--mutants-killed", "2"],
                    "--replacement-layer",
                ),
                (
                    vec!["--replacement-layer", "boundary_proof", "--mutants-tested", "2", "--mutants-killed", "2"],
                    "--retired-layer",
                ),
                (
                    vec!["--replacement-layer", "boundary_proof", "--retired-layer", "guidance", "--mutants-killed", "2"],
                    "--mutants-tested",
                ),
                (
                    vec!["--replacement-layer", "boundary_proof", "--retired-layer", "guidance", "--mutants-tested", "2"],
                    "--mutants-killed",
                ),
            ] {
                let mut argv = vec![
                    "babl-f", "decide", "--signal-log", "s.jsonl", "--target", "1:1",
                    "--verdict", "accept", "--rationale", "ok",
                ];
                argv.extend(extra);
                prop_assert_eq!(
                    parse_cli_args(argv),
                    Err(CliParseError::MissingRequiredFlag(missing))
                );
            }
            for (extra, flag_name) in [
                (vec!["--commit", "bad"], "--commit"),
                (vec!["--supersedes", " "], "--supersedes"),
                (vec!["--winning-rule", " "], "--winning-rule"),
                (vec!["--yielding-rule", " "], "--yielding-rule"),
                (vec!["--trade-off-why", " "], "--trade-off-why"),
                (vec!["--trade-off-context", " "], "--trade-off-context"),
                (vec!["--replacement-layer", "bad"], "--replacement-layer"),
                (vec!["--retired-layer", "bad"], "--retired-layer"),
                (vec!["--mutants-tested", "bad"], "--mutants-tested"),
                (vec!["--mutants-killed", "bad"], "--mutants-killed"),
            ] {
                let mut argv = vec![
                    "babl-f", "decide", "--signal-log", "s.jsonl", "--target", "1:1",
                    "--verdict", "accept", "--rationale", "ok",
                ];
                argv.extend(extra);
                let is_invalid = matches!(
                    parse_cli_args(argv),
                    Err(CliParseError::InvalidFlagValue { flag, .. }) if flag == flag_name
                );
                prop_assert!(is_invalid);
            }
            let bad_target = matches!(
                parse_cli_args([
                    "babl-f", "decide", "--signal-log", "s.jsonl", "--target", "bad",
                    "--verdict", "accept", "--rationale", "ok",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--target", .. })
            );
            prop_assert!(bad_target);
            let bad_verdict = matches!(
                parse_cli_args([
                    "babl-f", "decide", "--signal-log", "s.jsonl", "--target", "1:1",
                    "--verdict", "bad", "--rationale", "ok",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--verdict", .. })
            );
            prop_assert!(bad_verdict);
            let bad_rat = matches!(
                parse_cli_args([
                    "babl-f", "decide", "--signal-log", "s.jsonl", "--target", "1:1",
                    "--verdict", "accept", "--rationale", " ",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--rationale", .. })
            );
            prop_assert!(bad_rat);
            prop_assert_eq!(
                parse_cli_args(["babl-f", "propose", "--signal-log", "s.jsonl", "--record", "--record"]),
                Err(CliParseError::DuplicateFlag("--record"))
            );
            for flag in [
                "--commit",
                "--target",
                "--verdict",
                "--rationale",
                "--supersedes",
                "--winning-rule",
                "--yielding-rule",
                "--trade-off-why",
                "--trade-off-context",
                "--replacement-layer",
                "--retired-layer",
                "--mutants-tested",
                "--mutants-killed",
                "--fix",
                "--candidate",
                "--kind",
                "--rule-id",
                "--timeout-secs",
                "--crate",
                "--tag",
                "--burndown",
                "--plan-file",
                "--draft-branch",
                "--autofix-tool",
            ] {
                prop_assert_eq!(
                    requested_output_format_os(["babl-f", "decide", flag, "--json"]),
                    OutputFormat::Json
                );
            }

            // Cover babl-f backtest CLI parsing, defaults, value parsers, and flag conflicts
            let fix = "0123456789abcdef0123456789abcdef01234567";
            prop_assert!(parse_cli_args([
                "babl-f", "backtest", "--fix", fix, "--candidate", "clippy::unwrap_used",
            ]).is_ok());
            prop_assert!(parse_cli_args([
                "babl-f", "backtest", "--fix", fix, "--candidate", "clippy::unwrap_used",
                "--signal-log", "s.jsonl",
            ]).is_ok());
            prop_assert!(parse_cli_args([
                "babl-f", "backtest", "--fix", fix, "--candidate", "clippy::unwrap_used",
                "--kind", "xtask-verify-check", "--rule-id", "rule:u", "--repo", "/tmp/r",
                "--scratch-dir", "/tmp/sc", "--signal-log", "s.jsonl", "--timeout-secs", "90",
                "--stratum", "L3", "--crate", "symbiote-babl", "--tag", "@BABL-21",
                "--burndown", "queue-plan-task", "--plan-file", "plan.yaml", "--json",
            ]).is_ok());
            prop_assert!(parse_cli_args([
                "babl-f", "backtest", "--fix", fix, "--candidate", "r.yml",
                "--kind", "ast-grep-rule", "--signal-log", "s.jsonl",
                "--burndown", "draft-branch", "--draft-branch", "draft/x",
                "--autofix-tool", "ast-grep-rewrite",
            ]).is_ok());
            prop_assert_eq!(
                parse_cli_args([
                    "babl-f", "backtest", "--fix", fix, "--candidate", "c",
                    "--signal-log", "s.jsonl", "--plan-file", "plan.yaml",
                ]),
                Err(CliParseError::ConflictingFlags { first: "--plan-file", second: "--burndown" })
            );
            prop_assert_eq!(
                parse_cli_args([
                    "babl-f", "backtest", "--fix", fix, "--candidate", "c",
                    "--signal-log", "s.jsonl", "--draft-branch", "draft/x",
                ]),
                Err(CliParseError::ConflictingFlags { first: "--draft-branch", second: "--burndown" })
            );
            prop_assert_eq!(
                parse_cli_args([
                    "babl-f", "backtest", "--fix", fix, "--candidate", "c",
                    "--signal-log", "s.jsonl", "--autofix-tool", "clippy-fix",
                ]),
                Err(CliParseError::ConflictingFlags { first: "--autofix-tool", second: "--burndown" })
            );
            prop_assert_eq!(
                parse_cli_args([
                    "babl-f", "backtest", "--fix", fix, "--candidate", "c",
                    "--signal-log", "s.jsonl", "--burndown", "draft-branch",
                ]),
                Err(CliParseError::MissingRequiredFlag("--draft-branch"))
            );
            for bad_argv in [
                vec!["babl-f", "backtest", "--fix", "bad", "--candidate", "c", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", " ", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--kind", "bad", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--rule-id", " ", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--timeout-secs", "0", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--crate", "BadCrate", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--crate", "symbiote-babl", "--crate", "symbiote-babl", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--tag", "bad", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--tag", "@BABL-21", "--tag", "@BABL-21", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--burndown", "bad", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--burndown", "queue-plan-task", "--plan-file", " ", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--burndown", "draft-branch", "--draft-branch", " ", "--signal-log", "s.jsonl"],
                vec!["babl-f", "backtest", "--fix", fix, "--candidate", "c", "--burndown", "draft-branch", "--draft-branch", "draft/x", "--autofix-tool", "bad", "--signal-log", "s.jsonl"],
            ] {
                let is_invalid = matches!(
                    parse_cli_args(bad_argv),
                    Err(CliParseError::InvalidFlagValue { .. })
                );
                prop_assert!(is_invalid);
            }
        }
    }
}
