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
        #[cfg(feature = "sim")]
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
            override_polls in prop::option::of(1usize..=crate::cli::MAX_BLOCKED_POLLS),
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
                    if opts.max_blocked_polls.as_usize() == expected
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
