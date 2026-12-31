use core::str::FromStr;

use symbiote_adapter_cli::{
    ChildEnvPolicyError, CliExecutionMode, CliProviderKind, EnvVarName, MAX_OPERATIONAL_ENV_VARS,
    MAX_SECRET_ENV_VARS, OperationalEnvVarName, SecretEnvVarName,
};
use symbiote_adapter_llm::{EndpointUrl, ModelName};
use symbiote_plan::PlanFilter;
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::SimSeed;
use verin::ClosedSet;

use super::{
    AppCommand, CatalogMode, CliCommand, CliEnvPassthrough, CliParseError, CliProviderChoice,
    DEFAULT_DST_SEEDS, DEFAULT_MAX_BLOCKED_POLLS, DEFAULT_MAX_TICKS, DEFAULT_PLAN_CAPACITY,
    DEFAULT_PLAN_MAX_TICKS, DEFAULT_POLL_INTERVAL_MS, DemoMode, ExecutionMode, GoalText,
    MAX_BLOCKED_POLLS, MaxBlockedPolls, MaxTicks, OutputFormat, PlanCapacity, PlanFilterMode,
    PlanPath, PollIntervalMs, ProviderChoice, ReconcileEvidence, ReconcileOptions, ReconcileTarget,
    ResumeMode, RunOptions, RunPlanOptions, SeedCount, StateDirPath, StatusOptions, parse_cli_args,
    parse_cli_args_os, usage_text,
};
#[cfg(feature = "sim")]
use super::{DEFAULT_SEED, DemoOptions, DstOptions};

mod output_format_and_demo_mode {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values() {
        assert_eq!(OutputFormat::members(), &[OutputFormat::Text, OutputFormat::Json]);
        for (idx, &fmt) in OutputFormat::members().iter().enumerate() {
            assert_eq!(fmt.index(), idx);
            assert_eq!(OutputFormat::parse(fmt.as_str()), Ok(fmt));
            assert_eq!(OutputFormat::from_str(fmt.as_str()), Ok(fmt));
            assert_eq!(fmt.to_string(), fmt.as_str());
        }
        assert!(OutputFormat::parse("xml").is_err());

        assert_eq!(DemoMode::members(), &[DemoMode::Clean, DemoMode::Chaos]);
        for (idx, &mode) in DemoMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(DemoMode::parse(mode.as_str()), Ok(mode));
            assert_eq!(DemoMode::from_str(mode.as_str()), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert!(DemoMode::parse("invalid").is_err());
    }
}

mod app_command {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values() {
        #[cfg(feature = "sim")]
        assert_eq!(
            AppCommand::members(),
            &[
                AppCommand::Demo,
                AppCommand::Dst,
                AppCommand::Schema,
                AppCommand::Run,
                AppCommand::RunPlan,
                AppCommand::Status,
                AppCommand::Reconcile,
                AppCommand::Watch,
                AppCommand::Review,
                AppCommand::BablF,
            ]
        );
        #[cfg(not(feature = "sim"))]
        assert_eq!(
            AppCommand::members(),
            &[
                AppCommand::Schema,
                AppCommand::Run,
                AppCommand::RunPlan,
                AppCommand::Status,
                AppCommand::Reconcile,
                AppCommand::Watch,
                AppCommand::Review,
                AppCommand::BablF,
            ]
        );
        for (idx, &cmd) in AppCommand::members().iter().enumerate() {
            assert_eq!(cmd.index(), idx);
            assert_eq!(*cmd.refined_index().as_inner(), idx);
            assert_eq!(AppCommand::verus_from_index(idx), Some(cmd));
            assert_eq!(AppCommand::verus_parse_bytes(cmd.as_str().as_bytes()), Some(cmd));
            assert_eq!(AppCommand::parse(cmd.as_str()), Ok(cmd));
            assert_eq!(AppCommand::from_str(cmd.as_str()), Ok(cmd));
            assert_eq!(cmd.to_string(), cmd.as_str());
        }
        assert_eq!(AppCommand::verus_from_index(AppCommand::members().len()), None);
        assert_eq!(AppCommand::verus_parse_bytes(b"unknown"), None);
        assert!(AppCommand::parse("unknown").is_err());
        assert!(AppCommand::from_str("unknown").is_err());
    }
}

mod provider_choice {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values() {
        assert_eq!(
            ProviderChoice::members(),
            &[ProviderChoice::Agy, ProviderChoice::Codex, ProviderChoice::OpenResponses]
        );
        for (idx, &choice) in ProviderChoice::members().iter().enumerate() {
            assert_eq!(choice.index(), idx);
            assert_eq!(*choice.refined_index().as_inner(), idx);
            assert_eq!(ProviderChoice::verus_from_index(idx), Some(choice));
            assert_eq!(ProviderChoice::verus_parse_bytes(choice.as_str().as_bytes()), Some(choice));
            assert_eq!(ProviderChoice::parse(choice.as_str()), Ok(choice));
            assert_eq!(ProviderChoice::from_str(choice.as_str()), Ok(choice));
            assert_eq!(choice.to_string(), choice.as_str());
        }
        assert_eq!(ProviderChoice::verus_from_index(3), None);
        assert_eq!(ProviderChoice::verus_parse_bytes(b"other"), None);
        assert!(ProviderChoice::parse("other").is_err());
        assert!(ProviderChoice::from_str("other").is_err());
    }
}

mod seed_count {
    use core::num::NonZeroU32;

    use super::*;

    #[test]
    fn enforces_bounds_1_to_100_000() {
        assert_eq!(SeedCount::const_new::<DEFAULT_DST_SEEDS>().as_u32(), 25);
        assert_eq!(SeedCount::const_new::<DEFAULT_DST_SEEDS>().as_u64(), 25);
        assert_eq!(SeedCount::from_str("1").map(SeedCount::as_u64), Ok(1));
        assert_eq!(
            NonZeroU32::new(100_000)
                .and_then(|nz| SeedCount::try_from(nz).ok())
                .map(SeedCount::as_u64),
            Some(100_000)
        );
        assert_eq!(SeedCount::const_new::<1>().to_string(), "1");
        assert!(SeedCount::from_str("0").is_err());
        assert_eq!(NonZeroU32::new(100_001).map(|nz| SeedCount::try_new(nz).is_err()), Some(true));
        assert!(SeedCount::from_str("bad").is_err());
    }
}

mod max_ticks {
    use core::num::NonZeroU16;

    use super::*;

    #[test]
    fn enforces_bounds_1_to_10_000() {
        assert_eq!(MaxTicks::const_new::<DEFAULT_MAX_TICKS>().as_u16(), 128);
        assert_eq!(MaxTicks::const_new::<DEFAULT_MAX_TICKS>().as_usize(), 128);
        assert_eq!(
            MaxTicks::const_new::<DEFAULT_PLAN_MAX_TICKS>().as_u16(),
            symbiote_plan::MAX_COMPILED_PLAN_TICKS
        );
        assert_eq!(
            usize::from(DEFAULT_PLAN_MAX_TICKS),
            symbiote_plan::MAX_PLAN_TASKS
                * usize::from(symbiote_plan::PLAN_TRANSITION_LIFECYCLE_TICKS)
                + usize::from(symbiote_plan::PLAN_COMPLETION_TICKS)
        );
        assert_eq!(MaxTicks::from_str("1").map(MaxTicks::as_usize), Ok(1));
        assert_eq!(
            NonZeroU16::new(10_000)
                .and_then(|nz| MaxTicks::try_from(nz).ok())
                .map(MaxTicks::as_usize),
            Some(10_000)
        );
        assert_eq!(MaxTicks::try_from_usize(0), None);
        assert_eq!(MaxTicks::try_from_usize(10_001), None);
        assert_eq!(MaxTicks::try_from_usize(usize::MAX), None);
        assert_eq!(MaxTicks::const_new::<1>().to_string(), "1");
        assert!(MaxTicks::from_str("0").is_err());
        assert_eq!(NonZeroU16::new(10_001).map(|nz| MaxTicks::try_new(nz).is_err()), Some(true));
        assert!(MaxTicks::from_str("bad").is_err());
    }
}

mod goal_text {
    use super::*;

    #[test]
    fn trims_and_enforces_non_empty_bound() {
        let trimmed = GoalText::try_new("  ship feature  ".to_owned());
        assert_eq!(trimmed.as_ref().map(GoalText::as_str), Ok("ship feature"));
        assert_eq!(trimmed.as_ref().map(ToString::to_string).as_deref(), Ok("ship feature"));
        assert_eq!(GoalText::from_str("plan").as_ref().map(GoalText::as_str), Ok("plan"));
        assert_eq!(GoalText::try_from("verify").as_ref().map(GoalText::as_str), Ok("verify"));
        assert!(GoalText::try_new(String::new()).is_err());
        assert!(GoalText::try_new("   ".to_owned()).is_err());
        assert!(GoalText::try_new("a".repeat(4097)).is_err());
    }
}

mod cli_parse_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let cases = [
            CliParseError::MissingSubcommand,
            CliParseError::UnknownSubcommand("bogus".to_owned()),
            CliParseError::MissingPositionalArgument("<plan.yaml>"),
            CliParseError::UnexpectedArgument("extra".to_owned()),
            CliParseError::UnknownFlag("--bogus".to_owned()),
            CliParseError::DuplicateFlag("--seed"),
            CliParseError::SecretFlagForbidden("--api-key"),
            CliParseError::InvalidUtf8Argument,
            CliParseError::MissingFlagValue("--seed"),
            CliParseError::InvalidFlagValue {
                flag: "--seed",
                value: "abc".to_owned(),
                detail: "invalid digit".to_owned(),
            },
            CliParseError::MissingRequiredFlag("--goal"),
            CliParseError::ConflictingFlags { first: "--resume", second: "--dry-run" },
            CliParseError::UnsupportedFlagForProvider {
                flag: "--base-url",
                provider: ProviderChoice::Agy,
            },
        ];
        for err in cases {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod usage_text {
    use super::*;

    #[test]
    fn mentions_all_subcommands() {
        let text = usage_text();
        assert!(text.starts_with("Usage: sym "));
        #[cfg(feature = "sim")]
        {
            assert!(text.contains("demo"));
            assert!(text.contains("dst"));
        }
        #[cfg(not(feature = "sim"))]
        {
            assert!(!text.contains("demo"));
            assert!(!text.contains("dst"));
        }
        assert!(text.contains("schema"));
        assert!(text.contains("run"));
        assert!(text.contains("run-plan"));
        assert!(text.contains("status"));
        assert!(text.contains("reconcile"));
        assert!(text.contains("watch"));
    }
}

mod run_plan_types {
    use super::*;

    #[test]
    fn round_trips_closed_sets_and_enforces_domain_bounds() {
        assert_eq!(
            CliProviderChoice::members(),
            &[CliProviderChoice::Agy, CliProviderChoice::Codex]
        );
        assert_eq!(CliProviderChoice::Agy.to_cli_provider_kind(), CliProviderKind::Agy);
        assert_eq!(CliProviderChoice::Codex.to_cli_provider_kind(), CliProviderKind::Codex);
        assert_eq!(CliProviderChoice::Agy.to_provider_choice(), ProviderChoice::Agy);
        assert_eq!(CliProviderChoice::Codex.to_provider_choice(), ProviderChoice::Codex);
        for (idx, &choice) in CliProviderChoice::members().iter().enumerate() {
            assert_eq!(choice.index(), idx);
            assert_eq!(CliProviderChoice::parse(choice.as_str()), Ok(choice));
        }

        assert_eq!(
            PlanFilterMode::members(),
            &[PlanFilterMode::Runnable, PlanFilterMode::All, PlanFilterMode::Pending]
        );
        assert_eq!(PlanFilterMode::Runnable.to_plan_filter(), PlanFilter::Runnable);
        assert_eq!(PlanFilterMode::All.to_plan_filter(), PlanFilter::All);
        assert_eq!(PlanFilterMode::Pending.to_plan_filter(), PlanFilter::PendingOnly);
        for (idx, &mode) in PlanFilterMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(PlanFilterMode::parse(mode.as_str()), Ok(mode));
        }

        assert_eq!(ResumeMode::members(), &[ResumeMode::Fresh, ResumeMode::Resume]);
        for (idx, &mode) in ResumeMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(ResumeMode::parse(mode.as_str()), Ok(mode));
        }

        assert_eq!(ExecutionMode::members(), &[ExecutionMode::Execute, ExecutionMode::DryRun]);
        for (idx, &mode) in ExecutionMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(ExecutionMode::parse(mode.as_str()), Ok(mode));
        }

        assert_eq!(
            PlanPath::from_str("  plan.yaml  ").as_ref().map(PlanPath::as_str),
            Ok("plan.yaml")
        );
        assert!(PlanPath::try_new("   ".to_owned()).is_err());
        assert!(PlanPath::try_new("a\nb".to_owned()).is_err());

        assert_eq!(
            StateDirPath::from_str("  .symbiote/s1 ").as_ref().map(StateDirPath::as_str),
            Ok(".symbiote/s1")
        );
        assert!(StateDirPath::try_new(String::new()).is_err());

        assert_eq!(PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>().as_u16(), 50);
        assert_eq!(PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>().as_u64(), 50);
        assert!(PollIntervalMs::from_str("0").is_err());
        assert_eq!(
            core::num::NonZeroU16::new(60_001).map(|nz| PollIntervalMs::try_new(nz).is_err()),
            Some(true)
        );

        assert_eq!(MaxBlockedPolls::const_new::<DEFAULT_MAX_BLOCKED_POLLS>().as_u32(), 72_001);
        assert_eq!(MaxBlockedPolls::const_new::<DEFAULT_MAX_BLOCKED_POLLS>().as_usize(), 72_001);
        assert_eq!(
            u64::from(DEFAULT_MAX_BLOCKED_POLLS) * u64::from(DEFAULT_POLL_INTERVAL_MS),
            3_600_050
        );
        assert!(MaxBlockedPolls::from_str("0").is_err());
        assert_eq!(
            core::num::NonZeroU32::new(MAX_BLOCKED_POLLS)
                .map(|nz| MaxBlockedPolls::try_new(nz).is_ok()),
            Some(true)
        );
        assert_eq!(
            core::num::NonZeroU32::new(MAX_BLOCKED_POLLS + 1)
                .map(|nz| MaxBlockedPolls::try_new(nz).is_err()),
            Some(true)
        );
    }
}

mod plan_capacity {
    use super::*;

    mod resolve_fresh {
        use super::*;

        #[test]
        fn returns_default_plan_capacity_or_explicit_value() {
            assert_eq!(PlanCapacity::default(), PlanCapacity::Default);
            assert_eq!(
                PlanCapacity::Default.resolve_fresh(),
                Capacity::const_new::<DEFAULT_PLAN_CAPACITY>()
            );
            assert_eq!(
                PlanCapacity::Explicit(Capacity::const_new::<7>()).resolve_fresh(),
                Capacity::const_new::<7>()
            );
        }
    }

    mod resolve_resumed {
        use super::*;

        #[test]
        fn restores_persisted_on_default_and_validates_explicit_parity() {
            let persisted = Capacity::const_new::<3>();
            assert_eq!(PlanCapacity::Default.resolve_resumed(persisted), Ok(persisted));
            assert_eq!(
                PlanCapacity::Explicit(Capacity::const_new::<3>()).resolve_resumed(persisted),
                Ok(persisted)
            );
            assert_eq!(
                PlanCapacity::Explicit(Capacity::const_new::<2>()).resolve_resumed(persisted),
                Err(Capacity::const_new::<2>())
            );
        }
    }
}

mod parse_cli_args {
    use super::*;

    #[test]
    fn parses_demo_dst_schema_and_run_with_defaults_and_overrides() {
        #[cfg(feature = "sim")]
        {
            assert_eq!(
                parse_cli_args(["demo"]),
                Ok(CliCommand::Demo(DemoOptions {
                    seed: SimSeed::new(DEFAULT_SEED),
                    mode: DemoMode::Clean,
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed", "42", "--chaos", "--json"]),
                Ok(CliCommand::Demo(DemoOptions {
                    seed: SimSeed::new(42),
                    mode: DemoMode::Chaos,
                    format: OutputFormat::Json,
                }))
            );

            assert_eq!(
                parse_cli_args(["dst"]),
                Ok(CliCommand::Dst(DstOptions {
                    start_seed: SimSeed::new(DEFAULT_SEED),
                    seeds: SeedCount::const_new::<DEFAULT_DST_SEEDS>(),
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["dst", "--start-seed", "10", "--seeds", "5", "--json"]),
                Ok(CliCommand::Dst(DstOptions {
                    start_seed: SimSeed::new(10),
                    seeds: SeedCount::const_new::<5>(),
                    format: OutputFormat::Json,
                }))
            );
        }
        #[cfg(not(feature = "sim"))]
        {
            assert_eq!(
                parse_cli_args(["demo"]),
                Err(CliParseError::UnknownSubcommand("demo".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["dst"]),
                Err(CliParseError::UnknownSubcommand("dst".to_owned()))
            );
        }

        assert_eq!(parse_cli_args(["schema"]), Ok(CliCommand::Schema));

        let setup = GoalText::from_str("build feature")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .zip(EndpointUrl::from_str("https://api.example.com/v1").ok());
        assert_eq!(
            setup.map(|((g, m), url)| {
                assert_eq!(
                    parse_cli_args([
                        "run",
                        "--provider",
                        "openresponses",
                        "--goal",
                        "  build feature  ",
                        "--model",
                        "gpt-5.4",
                        "--base-url",
                        "https://api.example.com/v1",
                        "--max-ticks",
                        "64",
                        "--json",
                    ]),
                    Ok(CliCommand::Run(RunOptions {
                        provider: ProviderChoice::OpenResponses,
                        goal: g,
                        model: Some(m),
                        base_url: Some(url),
                        worker_mode: CliExecutionMode::ReadOnly,
                        env_passthrough: crate::CliEnvPassthrough::empty(),
                        max_ticks: MaxTicks::const_new::<64>(),
                        format: OutputFormat::Json,
                    }))
                );
            }),
            Some(())
        );
    }

    #[test]
    fn parses_and_validates_run_worker_mode() {
        let checked = GoalText::from_str("build feature").ok().map(|g| {
            assert_eq!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "agy",
                    "--goal",
                    "build feature",
                    "--worker-mode",
                    "workspace-write",
                ]),
                Ok(CliCommand::Run(RunOptions {
                    provider: ProviderChoice::Agy,
                    goal: g.clone(),
                    model: None,
                    base_url: None,
                    worker_mode: CliExecutionMode::WorkspaceWrite,
                    env_passthrough: crate::CliEnvPassthrough::empty(),
                    max_ticks: MaxTicks::const_new::<DEFAULT_MAX_TICKS>(),
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "codex",
                    "--goal",
                    "build feature",
                    "--worker-mode",
                    "read-only",
                ]),
                Ok(CliCommand::Run(RunOptions {
                    provider: ProviderChoice::Codex,
                    goal: g,
                    model: None,
                    base_url: None,
                    worker_mode: CliExecutionMode::ReadOnly,
                    env_passthrough: crate::CliEnvPassthrough::empty(),
                    max_ticks: MaxTicks::const_new::<DEFAULT_MAX_TICKS>(),
                    format: OutputFormat::Text,
                }))
            );
        });
        assert_eq!(checked, Some(()));
        assert!(matches!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--worker-mode", "full"]),
            Err(CliParseError::InvalidFlagValue { flag: "--worker-mode", .. })
        ));
        assert_eq!(
            parse_cli_args([
                "run",
                "--provider",
                "openresponses",
                "--goal",
                "x",
                "--worker-mode",
                "workspace-write",
            ]),
            Err(CliParseError::UnsupportedFlagForProvider {
                flag: "--worker-mode",
                provider: ProviderChoice::OpenResponses,
            })
        );
    }

    #[test]
    fn rejects_invalid_demo_dst_and_schema_args() {
        assert_eq!(parse_cli_args(Vec::<String>::new()), Err(CliParseError::MissingSubcommand));
        assert_eq!(
            parse_cli_args(["unknown"]),
            Err(CliParseError::UnknownSubcommand("unknown".to_owned()))
        );
        #[cfg(feature = "sim")]
        {
            assert_eq!(
                parse_cli_args(["demo", "--bogus"]),
                Err(CliParseError::UnknownFlag("--bogus".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "positional"]),
                Err(CliParseError::UnexpectedArgument("positional".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            assert!(matches!(
                parse_cli_args(["demo", "--seed", "not-a-num"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seed", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--start-seed"]),
                Err(CliParseError::MissingFlagValue("--start-seed"))
            );
            assert!(matches!(
                parse_cli_args(["dst", "--start-seed", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--start-seed", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--seeds"]),
                Err(CliParseError::MissingFlagValue("--seeds"))
            );
            assert!(matches!(
                parse_cli_args(["dst", "--seeds", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
            ));
            assert!(matches!(
                parse_cli_args(["dst", "--seeds", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--bad"]),
                Err(CliParseError::UnknownFlag("--bad".to_owned()))
            );
        }
        assert_eq!(
            parse_cli_args(["schema", "--json"]),
            Err(CliParseError::UnknownFlag("--json".to_owned()))
        );
    }

    #[test]
    fn rejects_invalid_run_args_and_secret_flags() {
        assert_eq!(
            parse_cli_args(["run", "--goal", "x"]),
            Err(CliParseError::MissingRequiredFlag("--provider"))
        );
        assert_eq!(
            parse_cli_args(["run", "--provider", "agy"]),
            Err(CliParseError::MissingRequiredFlag("--goal"))
        );
        for flag in
            ["--provider", "--goal", "--model", "--base-url", "--worker-mode", "--max-ticks"]
        {
            assert_eq!(parse_cli_args(["run", flag]), Err(CliParseError::MissingFlagValue(flag)));
        }
        assert!(matches!(
            parse_cli_args(["run", "--provider", "invalid", "--goal", "x"]),
            Err(CliParseError::InvalidFlagValue { flag: "--provider", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "   "]),
            Err(CliParseError::InvalidFlagValue { flag: "--goal", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--model", "   "]),
            Err(CliParseError::InvalidFlagValue { flag: "--model", .. })
        ));
        assert!(matches!(
            parse_cli_args([
                "run",
                "--provider",
                "openresponses",
                "--goal",
                "x",
                "--base-url",
                "  ",
            ]),
            Err(CliParseError::InvalidFlagValue { flag: "--base-url", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--max-ticks", "abc"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--max-ticks", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
        ));
        assert_eq!(
            parse_cli_args([
                "run",
                "--provider",
                "codex",
                "--goal",
                "x",
                "--base-url",
                "https://api.example.com/v1",
            ]),
            Err(CliParseError::UnsupportedFlagForProvider {
                flag: "--base-url",
                provider: ProviderChoice::Codex,
            })
        );
        for (secret_flag, canonical) in [
            ("--api-key", "--api-key"),
            ("--api-key=sk-123", "--api-key"),
            ("--bearer-token", "--bearer-token"),
            ("--bearer-token=bt-999", "--bearer-token"),
            ("--token=xyz", "--token"),
            ("--secret", "--secret"),
            ("--secret=top-secret", "--secret"),
        ] {
            let err =
                parse_cli_args(["run", "--provider", "openresponses", "--goal", "x", secret_flag]);
            assert_eq!(err, Err(CliParseError::SecretFlagForbidden(canonical)));
            if let Err(ref parse_err) = err
                && let Some((_, val)) = secret_flag.split_once('=')
            {
                assert!(!parse_err.to_string().contains(val));
                assert!(!format!("{parse_err:?}").contains(val));
            }

            // Secret flags in position 0 (subcommand slot) and value slot also fail closed without echoing.
            let first_pos = parse_cli_args([secret_flag]);
            assert_eq!(first_pos, Err(CliParseError::SecretFlagForbidden(canonical)));
            let value_pos = parse_cli_args(["run", "--provider", "agy", "--goal", secret_flag]);
            assert_eq!(value_pos, Err(CliParseError::SecretFlagForbidden(canonical)));
        }
        // Prose containing a reserved flag name remains a valid goal.
        assert!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "never pass --api-key here"])
                .is_ok()
        );
    }

    fn default_run_plan_options(path: PlanPath) -> RunPlanOptions {
        RunPlanOptions {
            plan_path: path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: crate::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Default,
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<DEFAULT_PLAN_MAX_TICKS>(),
            poll_ms: PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<DEFAULT_MAX_BLOCKED_POLLS>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Text,
        }
    }

    #[test]
    fn parses_run_plan_with_defaults_and_full_overrides() {
        let checked = PlanPath::from_str("plan.yaml")
            .ok()
            .zip(ModelName::from_str("gemini-3.1-pro").ok())
            .zip(StateDirPath::from_str(".symbiote/run1").ok())
            .map(|((path, model), state_dir)| {
                let defaults = default_run_plan_options(path.clone());
                assert_eq!(
                    parse_cli_args(["run-plan", "plan.yaml"]),
                    Ok(CliCommand::RunPlan(defaults.clone()))
                );

                assert_eq!(
                    parse_cli_args([
                        "run-plan",
                        "  plan.yaml  ",
                        "--provider",
                        "codex",
                        "--worker-mode",
                        "workspace-write",
                        "--model",
                        "gemini-3.1-pro",
                        "--capacity",
                        "8",
                        "--filter",
                        "pending",
                        "--state-dir",
                        ".symbiote/run1",
                        "--resume",
                        "--max-ticks",
                        "512",
                        "--poll-ms",
                        "10",
                        "--max-blocked-polls",
                        "500",
                        "--json",
                    ]),
                    Ok(CliCommand::RunPlan(RunPlanOptions {
                        plan_path: path.clone(),
                        provider: CliProviderChoice::Codex,
                        worker_mode: CliExecutionMode::WorkspaceWrite,
                        env_passthrough: crate::CliEnvPassthrough::empty(),
                        model: Some(model),
                        capacity: PlanCapacity::Explicit(Capacity::const_new::<8>()),
                        filter: PlanFilterMode::Pending,
                        catalog: CatalogMode::None,
                        state_dir: Some(state_dir),
                        resume: ResumeMode::Resume,
                        execution_mode: ExecutionMode::Execute,
                        max_ticks: MaxTicks::const_new::<512>(),
                        poll_ms: PollIntervalMs::const_new::<10>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<500>(),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                        gate_config: None,
                        format: OutputFormat::Json,
                    }))
                );

                assert_eq!(
                    parse_cli_args([
                        "run-plan",
                        "--dry-run",
                        "--filter",
                        "all",
                        "--catalog",
                        "starter",
                        "plan.yaml",
                    ]),
                    Ok(CliCommand::RunPlan(RunPlanOptions {
                        plan_path: path,
                        provider: CliProviderChoice::Agy,
                        worker_mode: CliExecutionMode::ReadOnly,
                        env_passthrough: crate::CliEnvPassthrough::empty(),
                        model: None,
                        capacity: PlanCapacity::Default,
                        filter: PlanFilterMode::All,
                        catalog: CatalogMode::Starter,
                        state_dir: None,
                        resume: ResumeMode::Fresh,
                        execution_mode: ExecutionMode::DryRun,
                        max_ticks: MaxTicks::const_new::<DEFAULT_PLAN_MAX_TICKS>(),
                        poll_ms: PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<DEFAULT_MAX_BLOCKED_POLLS>(
                        ),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                        gate_config: None,
                        format: OutputFormat::Text,
                    }))
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_invalid_run_plan_catalog_flags_and_workspace_write_conflict() {
        assert_eq!(CatalogMode::members(), &[CatalogMode::None, CatalogMode::Starter]);
        for &mode in CatalogMode::members() {
            assert_eq!(CatalogMode::parse(mode.as_str()), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--catalog", "custom"]),
            Err(CliParseError::InvalidFlagValue { flag: "--catalog", .. })
        ));
        assert_eq!(
            parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--catalog",
                "starter",
                "--worker-mode",
                "workspace-write",
            ]),
            Err(CliParseError::ConflictingFlags { first: "--catalog", second: "--worker-mode" })
        );
    }

    #[test]
    fn rejects_invalid_run_plan_arguments_and_conflicting_flags() {
        assert_eq!(
            parse_cli_args(["run-plan"]),
            Err(CliParseError::MissingPositionalArgument("<plan.yaml>"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "a.yaml", "b.yaml"]),
            Err(CliParseError::UnexpectedArgument("b.yaml".to_owned()))
        );
        assert!(matches!(
            parse_cli_args(["run-plan", "   "]),
            Err(CliParseError::InvalidFlagValue { flag: "<plan.yaml>", .. })
        ));
        for flag in [
            "--provider",
            "--worker-mode",
            "--model",
            "--capacity",
            "--filter",
            "--catalog",
            "--state-dir",
            "--max-ticks",
            "--poll-ms",
            "--max-blocked-polls",
        ] {
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", flag]),
                Err(CliParseError::MissingFlagValue(flag))
            );
        }
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--provider", "openresponses"]),
            Err(CliParseError::InvalidFlagValue { flag: "--provider", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--worker-mode", "full-access"]),
            Err(CliParseError::InvalidFlagValue { flag: "--worker-mode", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--model", "   "]),
            Err(CliParseError::InvalidFlagValue { flag: "--model", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--capacity", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--capacity", "65"]),
            Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--capacity", "bad"]),
            Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--filter", "unknown"]),
            Err(CliParseError::InvalidFlagValue { flag: "--filter", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--state-dir", "   "]),
            Err(CliParseError::InvalidFlagValue { flag: "--state-dir", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--max-ticks", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--poll-ms", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--poll-ms", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--poll-ms", "bad"]),
            Err(CliParseError::InvalidFlagValue { flag: "--poll-ms", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--max-blocked-polls", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-blocked-polls", .. })
        ));
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--resume"]),
            Err(CliParseError::MissingRequiredFlag("--state-dir"))
        );
        assert_eq!(
            parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--state-dir",
                ".symbiote/s",
                "--resume",
                "--dry-run",
            ]),
            Err(CliParseError::ConflictingFlags { first: "--resume", second: "--dry-run" })
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--api-key", "sk-123"]),
            Err(CliParseError::SecretFlagForbidden("--api-key"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--unknown"]),
            Err(CliParseError::UnknownFlag("--unknown".to_owned()))
        );
    }

    #[test]
    fn rejects_flag_like_values_instead_of_consuming_next_flag() {
        for flag in [
            "--provider",
            "--worker-mode",
            "--model",
            "--capacity",
            "--filter",
            "--catalog",
            "--state-dir",
            "--max-ticks",
            "--poll-ms",
            "--max-blocked-polls",
        ] {
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", flag, "--dry-run"]),
                Err(CliParseError::MissingFlagValue(flag))
            );
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", flag, "-x"]),
                Err(CliParseError::MissingFlagValue(flag))
            );
        }
        #[cfg(feature = "sim")]
        {
            assert_eq!(
                parse_cli_args(["demo", "--seed", "--json"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            for flag in ["--start-seed", "--seeds"] {
                assert_eq!(
                    parse_cli_args(["dst", flag, "--json"]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
        }
        for flag in
            ["--provider", "--goal", "--model", "--base-url", "--worker-mode", "--max-ticks"]
        {
            assert_eq!(
                parse_cli_args(["run", flag, "--json"]),
                Err(CliParseError::MissingFlagValue(flag))
            );
        }
    }

    #[test]
    fn parses_and_validates_status_args() {
        let checked = StateDirPath::from_str(".symbiote/s1").ok().map(|dir| {
            assert_eq!(
                parse_cli_args(["status", ".symbiote/s1"]),
                Ok(CliCommand::Status(StatusOptions {
                    state_dir: dir.clone(),
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["status", "--json", "  .symbiote/s1  "]),
                Ok(CliCommand::Status(StatusOptions {
                    state_dir: dir,
                    format: OutputFormat::Json,
                }))
            );
        });
        assert_eq!(checked, Some(()));
        assert_eq!(
            parse_cli_args(["status"]),
            Err(CliParseError::MissingPositionalArgument("<state-dir>"))
        );
        assert_eq!(
            parse_cli_args(["status", "dir1", "dir2"]),
            Err(CliParseError::UnexpectedArgument("dir2".to_owned()))
        );
        assert!(matches!(
            parse_cli_args(["status", "   "]),
            Err(CliParseError::InvalidFlagValue { flag: "<state-dir>", .. })
        ));
        assert_eq!(
            parse_cli_args(["status", "dir1", "--unknown"]),
            Err(CliParseError::UnknownFlag("--unknown".to_owned()))
        );
        assert_eq!(
            parse_cli_args(["status", "dir1", "--api-key", "sk"]),
            Err(CliParseError::SecretFlagForbidden("--api-key"))
        );
    }

    #[test]
    fn supports_help_version_double_dash_inline_hyphen_and_rejects_repeats_and_dry_run_state_dir() {
        // --help / -h / help / subcommand --help and --version / -V return Help / Version cleanly.
        for help_args in [
            vec!["--help"],
            vec!["-h"],
            vec!["help"],
            #[cfg(feature = "sim")]
            vec!["demo", "--help"],
            vec!["run-plan", "-h"],
        ] {
            assert!(
                matches!(parse_cli_args(&help_args), Ok(CliCommand::Help(ref t)) if t.as_str().contains("Usage:"))
            );
        }
        for ver_args in [vec!["--version"], vec!["-V"]] {
            assert!(
                matches!(parse_cli_args(&ver_args), Ok(CliCommand::Version(ref t)) if t.as_str().starts_with("sym "))
            );
        }

        // Repeated single-value flags fail closed.
        #[cfg(feature = "sim")]
        assert_eq!(
            parse_cli_args(["demo", "--seed", "1", "--seed", "2"]),
            Err(CliParseError::DuplicateFlag("--seed"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--capacity", "1", "--capacity", "2"]),
            Err(CliParseError::DuplicateFlag("--capacity"))
        );

        // --dry-run cannot combine with --state-dir.
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--dry-run", "--state-dir", ".symbiote/s"]),
            Err(CliParseError::ConflictingFlags { first: "--dry-run", second: "--state-dir" })
        );

        // `--` separator allows hyphen-prefixed positional paths and `--goal=-x` allows hyphen values.
        assert!(matches!(
            parse_cli_args(["run-plan", "--", "-plan.yaml"]),
            Ok(CliCommand::RunPlan(ref opts)) if opts.plan_path.as_str() == "-plan.yaml"
        ));
        assert!(matches!(
            parse_cli_args(["status", "--", "-dir"]),
            Ok(CliCommand::Status(ref opts)) if opts.state_dir.as_str() == "-dir"
        ));
        assert!(matches!(
            parse_cli_args(["run", "--provider", "agy", "--goal=-x"]),
            Ok(CliCommand::Run(ref opts)) if opts.goal.as_str() == "-x"
        ));

        // Non-UTF-8 secret flags fail closed with SecretFlagForbidden before UTF-8 conversion.
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            let bad_secret = OsString::from_vec(b"--api-key=\xff\xfe".to_vec());
            let res = parse_cli_args_os([
                OsString::from("run"),
                OsString::from("--provider"),
                OsString::from("openresponses"),
                OsString::from("--goal"),
                OsString::from("ship"),
                bad_secret,
            ]);
            assert_eq!(res, Err(CliParseError::SecretFlagForbidden("--api-key")));

            let bad_non_secret = OsString::from_vec(b"\xff\xfe".to_vec());
            let res_utf8 = parse_cli_args_os([OsString::from("status"), bad_non_secret]);
            assert_eq!(res_utf8, Err(CliParseError::InvalidUtf8Argument));
        }
    }

    #[test]
    fn parses_and_validates_reconcile_args() {
        let checked = StateDirPath::from_str(".symbiote/s1")
            .ok()
            .zip(ReconcileEvidence::from_str("worker process dead").ok())
            .map(|(dir, ev)| {
                assert_eq!(
                    parse_cli_args([
                        "reconcile",
                        "--state-dir",
                        ".symbiote/s1",
                        "--all",
                        "--evidence",
                        "worker process dead",
                        "--json",
                    ]),
                    Ok(CliCommand::Reconcile(ReconcileOptions {
                        state_dir: dir.clone(),
                        target: ReconcileTarget::All,
                        evidence: ev.clone(),
                        format: OutputFormat::Json,
                    }))
                );
                assert_eq!(
                    parse_cli_args([
                        "reconcile",
                        "--state-dir",
                        ".symbiote/s1",
                        "--job",
                        "7",
                        "--evidence",
                        "worker process dead",
                    ]),
                    Ok(CliCommand::Reconcile(ReconcileOptions {
                        state_dir: dir,
                        target: ReconcileTarget::Job(symbiote_kernel::JobId::const_new::<7>()),
                        evidence: ev,
                        format: OutputFormat::Text,
                    }))
                );
            });
        assert_eq!(checked, Some(()));
        assert_eq!(
            parse_cli_args([
                "reconcile",
                "--state-dir",
                ".symbiote/s1",
                "--job",
                "1",
                "--all",
                "--evidence",
                "dead",
            ]),
            Err(CliParseError::ConflictingFlags { first: "--job", second: "--all" })
        );
        assert_eq!(
            parse_cli_args(["reconcile", "--state-dir", ".symbiote/s1", "--evidence", "dead",]),
            Err(CliParseError::MissingRequiredFlag("--job or --all"))
        );
        assert!(matches!(
            parse_cli_args([
                "reconcile",
                "--state-dir",
                ".symbiote/s1",
                "--job",
                "0",
                "--evidence",
                "dead",
            ]),
            Err(CliParseError::InvalidFlagValue { flag: "--job", .. })
        ));
        assert!(matches!(
            parse_cli_args([
                "reconcile",
                "--state-dir",
                ".symbiote/s1",
                "--job",
                "abc",
                "--evidence",
                "dead",
            ]),
            Err(CliParseError::InvalidFlagValue { flag: "--job", .. })
        ));
        assert!(matches!(
            parse_cli_args([
                "reconcile",
                "--state-dir",
                ".symbiote/s1",
                "--all",
                "--evidence",
                "   ",
            ]),
            Err(CliParseError::InvalidFlagValue { flag: "--evidence", .. })
        ));
    }

    #[test]
    fn covers_option_defaults_and_closed_set_or_domain_serde_paths() {
        fn assert_closed_set_serde<T>(members: &[T])
        where
            T: Copy + Eq + core::fmt::Debug + serde::Serialize + serde::de::DeserializeOwned,
        {
            for &m in members {
                let encoded = serde_json::to_string(&m);
                assert!(encoded.is_ok());
                if let Ok(json_str) = encoded {
                    assert_eq!(serde_json::from_str::<T>(&json_str).ok(), Some(m));
                }
            }
            assert!(serde_json::from_str::<T>("\"__invalid__\"").is_err());
            assert!(serde_json::from_str::<T>("123").is_err());
        }

        #[cfg(feature = "sim")]
        {
            assert_eq!(
                DemoOptions::default(),
                DemoOptions {
                    seed: SimSeed::new(DEFAULT_SEED),
                    mode: DemoMode::Clean,
                    format: OutputFormat::Text,
                }
            );
            assert_eq!(
                DstOptions::default(),
                DstOptions {
                    start_seed: SimSeed::new(DEFAULT_SEED),
                    seeds: SeedCount::const_new::<DEFAULT_DST_SEEDS>(),
                    format: OutputFormat::Text,
                }
            );
        }

        assert_closed_set_serde(AppCommand::members());
        assert_closed_set_serde(ProviderChoice::members());
        assert_closed_set_serde(CliProviderChoice::members());
        assert_closed_set_serde(PlanFilterMode::members());
        assert_closed_set_serde(ResumeMode::members());
        assert_closed_set_serde(ExecutionMode::members());
        assert_closed_set_serde(OutputFormat::members());
        assert_closed_set_serde(DemoMode::members());

        assert_eq!(
            serde_json::from_str::<PlanPath>("\"plan.yaml\"").ok().as_ref().map(PlanPath::as_str),
            Some("plan.yaml")
        );
        assert!(serde_json::from_str::<PlanPath>("\"\"").is_err());
        assert!(serde_json::from_str::<PlanPath>("123").is_err());

        assert_eq!(
            serde_json::from_str::<StateDirPath>("\".symbiote/s1\"")
                .ok()
                .as_ref()
                .map(StateDirPath::as_str),
            Some(".symbiote/s1")
        );
        assert!(serde_json::from_str::<StateDirPath>("\"\"").is_err());
        assert!(serde_json::from_str::<StateDirPath>("\"/work/Müller/s1\"").is_ok());
        assert!(serde_json::from_str::<StateDirPath>("\"/work/\u{202e}/s1\"").is_err());
        assert!(serde_json::from_str::<StateDirPath>("123").is_err());

        assert_eq!(
            serde_json::from_str::<super::super::CliInfoText>("\"Usage: sym\"")
                .ok()
                .as_ref()
                .map(super::super::CliInfoText::as_str),
            Some("Usage: sym")
        );
        assert!(serde_json::from_str::<super::super::CliInfoText>("\"\"").is_err());
        assert!(serde_json::from_str::<super::super::CliInfoText>("123").is_err());

        assert_eq!(
            serde_json::from_str::<ReconcileEvidence>("\"exited\"")
                .ok()
                .as_ref()
                .map(ReconcileEvidence::as_str),
            Some("exited")
        );
        assert!(serde_json::from_str::<ReconcileEvidence>("\"\"").is_err());
        assert!(serde_json::from_str::<ReconcileEvidence>("123").is_err());

        assert_eq!(
            serde_json::from_str::<GoalText>("\"ship it\"").ok().as_ref().map(GoalText::as_str),
            Some("ship it")
        );
        assert!(serde_json::from_str::<GoalText>("\"\"").is_err());
        assert!(serde_json::from_str::<GoalText>("123").is_err());
    }

    #[test]
    fn covers_missing_values_duplicate_flags_and_scanner_helpers() {
        #[cfg(feature = "sim")]
        {
            assert_eq!(
                parse_cli_args(["demo", "--seed", "--help"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed", "--version"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed", "-xz"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            assert_eq!(
                parse_cli_args(["dst", "--start-seed", "--bogus"]),
                Err(CliParseError::MissingFlagValue("--start-seed"))
            );
            assert_eq!(
                parse_cli_args(["dst", "--seeds", "--bogus"]),
                Err(CliParseError::MissingFlagValue("--seeds"))
            );
        }
        assert_eq!(
            parse_cli_args(["run", "--provider", "agy", "--goal", "--bogus"]),
            Err(CliParseError::MissingFlagValue("--goal"))
        );
        assert_eq!(
            parse_cli_args([
                "run",
                "--provider",
                "openresponses",
                "--goal",
                "g",
                "--base-url",
                "--bogus"
            ]),
            Err(CliParseError::MissingFlagValue("--base-url"))
        );
        assert_eq!(
            parse_cli_args(["reconcile", "--state-dir", "d", "--job", "--bogus"]),
            Err(CliParseError::MissingFlagValue("--job"))
        );
        assert_eq!(
            parse_cli_args(["reconcile", "--state-dir", "d", "--all", "--evidence", "--bogus"]),
            Err(CliParseError::MissingFlagValue("--evidence"))
        );

        #[cfg(feature = "sim")]
        {
            assert_eq!(
                parse_cli_args(["demo", "--chaos", "--chaos"]),
                Err(CliParseError::DuplicateFlag("--chaos"))
            );
            assert_eq!(
                parse_cli_args(["demo", "--json", "--json"]),
                Err(CliParseError::DuplicateFlag("--json"))
            );
        }
        assert_eq!(
            parse_cli_args(["run-plan", "p.yaml", "--resume", "--resume", "--state-dir", "d"]),
            Err(CliParseError::DuplicateFlag("--resume"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "p.yaml", "--dry-run", "--dry-run"]),
            Err(CliParseError::DuplicateFlag("--dry-run"))
        );
        assert_eq!(
            parse_cli_args(["reconcile", "--state-dir", "d", "--all", "--all", "--evidence", "e"]),
            Err(CliParseError::DuplicateFlag("--all"))
        );
        assert_eq!(
            parse_cli_args([
                "reconcile",
                "--state-dir",
                "d",
                "--all",
                "--evidence",
                "a",
                "--evidence",
                "b"
            ]),
            Err(CliParseError::DuplicateFlag("--evidence"))
        );
        assert_eq!(super::super::canonical_flag_name("--unknown-xyz"), "<argument>");
    }

    #[test]
    fn covers_cli_info_text_bounds_and_flag_scanner_helpers() {
        assert_eq!(
            super::super::bound_cli_info_text(String::new())
                .as_ref()
                .map(super::super::CliInfoText::as_str),
            Ok(usage_text())
        );
        assert_eq!(
            super::super::bound_cli_info_text("a".repeat(20_000))
                .as_ref()
                .map(|t| t.as_str().len()),
            Ok(16_384)
        );
        assert!(matches!(
            super::super::try_cli_info_text(String::new()),
            Err(CliParseError::UnexpectedArgument(_))
        ));

        let argv_dd =
            vec!["sym".to_owned(), "--".to_owned(), "--max-ticks".to_owned(), "-x".to_owned()];
        assert_eq!(super::super::preceding_value_flag(&argv_dd, "-x"), None);
        assert_eq!(super::super::value_flag_missing_before_flag_token(&argv_dd), None);
        let argv_non_cluster = vec![
            "sym".to_owned(),
            "--max-ticks".to_owned(),
            "plain".to_owned(),
            "--other".to_owned(),
        ];
        assert_eq!(super::super::preceding_value_flag(&argv_non_cluster, "-x"), None);
        assert_eq!(
            super::super::preceding_value_flag(&argv_non_cluster, "plain"),
            Some("--max-ticks")
        );
        assert_eq!(super::super::preceding_value_flag(&argv_non_cluster, "-xyz"), None);
        let argv_long = vec!["sym".to_owned(), "--max-ticks".to_owned(), "--other".to_owned()];
        assert_eq!(super::super::preceding_value_flag(&argv_long, "-x"), None);
        let argv_short_miss = vec!["sym".to_owned(), "--max-ticks".to_owned(), "-yz".to_owned()];
        assert_eq!(super::super::preceding_value_flag(&argv_short_miss, "-x"), None);
    }

    #[test]
    fn covers_capacity_bounds_and_direct_map_clap_error_variants() {
        use clap::error::{ContextKind, ContextValue, ErrorKind};

        assert!(matches!(
            parse_cli_args(["run-plan", "p.yaml", "--capacity", "2000"]),
            Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "p.yaml", "--capacity", "65"]),
            Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
        ));

        let mut too_many_val = clap::Error::new(ErrorKind::TooManyValues);
        too_many_val.insert(ContextKind::InvalidValue, ContextValue::String("extra".to_owned()));
        assert_eq!(
            super::super::map_clap_error(&too_many_val, &[]),
            Err(CliParseError::UnexpectedArgument("extra".to_owned()))
        );
        let mut too_many_arg = clap::Error::new(ErrorKind::TooManyValues);
        too_many_arg
            .insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
        assert_eq!(
            super::super::map_clap_error(&too_many_arg, &[]),
            Err(CliParseError::UnexpectedArgument("--max-ticks".to_owned()))
        );

        let mut inv_none = clap::Error::new(ErrorKind::InvalidValue);
        inv_none.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
        assert_eq!(
            super::super::map_clap_error(&inv_none, &[]),
            Err(CliParseError::MissingFlagValue("--max-ticks"))
        );
        let mut inv_some = clap::Error::new(ErrorKind::InvalidValue);
        inv_some.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
        inv_some.insert(ContextKind::InvalidValue, ContextValue::String("nope".to_owned()));
        assert!(matches!(
            super::super::map_clap_error(&inv_some, &[]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", value, .. }) if value == "nope"
        ));

        let mut val_no_src = clap::Error::new(ErrorKind::ValueValidation);
        val_no_src.insert(ContextKind::InvalidArg, ContextValue::String("--max-ticks".to_owned()));
        val_no_src.insert(ContextKind::InvalidValue, ContextValue::String("bad".to_owned()));
        assert!(matches!(
            super::super::map_clap_error(&val_no_src, &[]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", value, .. }) if value == "bad"
        ));

        let mut missing_str = clap::Error::new(ErrorKind::MissingRequiredArgument);
        missing_str.insert(ContextKind::InvalidArg, ContextValue::String("--goal".to_owned()));
        assert_eq!(
            super::super::map_clap_error(&missing_str, &[]),
            Err(CliParseError::MissingRequiredFlag("--goal"))
        );
        let missing_empty = clap::Error::new(ErrorKind::MissingRequiredArgument);
        assert_eq!(
            super::super::map_clap_error(&missing_empty, &[]),
            Err(CliParseError::MissingRequiredFlag("<argument>"))
        );

        let fallback = clap::Error::raw(ErrorKind::Io, "simulated clap io error");
        assert!(matches!(
            super::super::map_clap_error(&fallback, &[]),
            Err(CliParseError::UnexpectedArgument(_))
        ));

        let argv_help =
            vec!["sym".to_owned(), "run".to_owned(), "--max-ticks".to_owned(), "--help".to_owned()];
        assert_eq!(
            super::super::map_clap_error(&clap::Error::new(ErrorKind::DisplayHelp), &argv_help),
            Err(CliParseError::MissingFlagValue("--max-ticks"))
        );
        let argv_ver = vec![
            "sym".to_owned(),
            "run".to_owned(),
            "--max-ticks".to_owned(),
            "--version".to_owned(),
        ];
        assert_eq!(
            super::super::map_clap_error(&clap::Error::new(ErrorKind::DisplayVersion), &argv_ver),
            Err(CliParseError::MissingFlagValue("--max-ticks"))
        );
    }

    #[test]
    fn redacts_direct_map_clap_error_values_for_pass_env_flags() {
        use clap::error::{ContextKind, ContextValue, ErrorKind};

        let mut inv_redacted = clap::Error::new(ErrorKind::InvalidValue);
        inv_redacted
            .insert(ContextKind::InvalidArg, ContextValue::String("--pass-secret-env".to_owned()));
        inv_redacted.insert(
            ContextKind::InvalidValue,
            ContextValue::String("KEY=SUPER_SECRET_CANARY".to_owned()),
        );
        let mapped_inv = super::super::map_clap_error(&inv_redacted, &[]);
        assert!(matches!(
            &mapped_inv,
            Err(CliParseError::InvalidFlagValue { flag: "--pass-secret-env", value, .. })
                if value == "<redacted>"
        ));
        assert!(!format!("{mapped_inv:?}").contains("SUPER_SECRET_CANARY"));

        let mut val_redacted = clap::Error::new(ErrorKind::ValueValidation);
        val_redacted.insert(ContextKind::InvalidArg, ContextValue::String("--pass-env".to_owned()));
        val_redacted.insert(
            ContextKind::InvalidValue,
            ContextValue::String("VAR=SUPER_SECRET_CANARY".to_owned()),
        );
        let mapped_val = super::super::map_clap_error(&val_redacted, &[]);
        assert!(matches!(
            &mapped_val,
            Err(CliParseError::InvalidFlagValue { flag: "--pass-env", value, .. })
                if value == "<redacted>"
        ));
        assert!(!format!("{mapped_val:?}").contains("SUPER_SECRET_CANARY"));
    }

    #[test]
    fn parses_and_redacts_provider_scoped_env_passthrough_flags() {
        let checked = (|| -> Option<()> {
            let parsed_run = parse_cli_args([
                "run",
                "--provider",
                "codex",
                "--goal",
                "ship",
                "--pass-env",
                "RUST_LOG",
                "--pass-env",
                "APP_REGION",
                "--pass-env",
                "RUST_LOG",
                "--pass-secret-env",
                "OPENAI_API_KEY",
                "--pass-secret-env",
                "CUSTOM_TOKEN",
            ])
            .ok()?;
            let CliCommand::Run(run_opts) = parsed_run else {
                return None;
            };
            assert_eq!(
                run_opts
                    .env_passthrough
                    .operational_vars()
                    .iter()
                    .map(OperationalEnvVarName::as_str)
                    .collect::<Vec<_>>(),
                vec!["APP_REGION", "RUST_LOG"]
            );
            assert_eq!(
                run_opts
                    .env_passthrough
                    .secret_vars()
                    .iter()
                    .map(SecretEnvVarName::as_str)
                    .collect::<Vec<_>>(),
                vec!["CUSTOM_TOKEN", "OPENAI_API_KEY"]
            );

            let parsed_plan = parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--pass-env",
                "RUST_BACKTRACE",
                "--pass-secret-env",
                "GEMINI_API_KEY",
            ])
            .ok()?;
            let CliCommand::RunPlan(plan_opts) = parsed_plan else {
                return None;
            };
            assert_eq!(
                plan_opts
                    .env_passthrough
                    .operational_vars()
                    .iter()
                    .map(OperationalEnvVarName::as_str)
                    .collect::<Vec<_>>(),
                vec!["RUST_BACKTRACE"]
            );
            assert_eq!(
                plan_opts
                    .env_passthrough
                    .secret_vars()
                    .iter()
                    .map(SecretEnvVarName::as_str)
                    .collect::<Vec<_>>(),
                vec!["GEMINI_API_KEY"]
            );

            for (flag, var_name) in
                [("--pass-env", "RUST_LOG"), ("--pass-secret-env", "OPENAI_API_KEY")]
            {
                assert_eq!(
                    parse_cli_args([
                        "run",
                        "--provider",
                        "openresponses",
                        "--goal",
                        "ship",
                        flag,
                        var_name,
                    ]),
                    Err(CliParseError::UnsupportedFlagForProvider {
                        flag,
                        provider: ProviderChoice::OpenResponses,
                    })
                );
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_invalid_and_oversized_env_passthrough_flags_without_leaking_values() {
        let checked = (|| -> Option<()> {
            let canary = "CANARY_VALUE_987654";
            for bad_args in [
                vec![
                    "run".to_owned(),
                    "--provider".to_owned(),
                    "codex".to_owned(),
                    "--goal".to_owned(),
                    "ship".to_owned(),
                    "--pass-secret-env".to_owned(),
                    format!("OPENAI_API_KEY={canary}"),
                ],
                vec![
                    "run-plan".to_owned(),
                    "plan.yaml".to_owned(),
                    "--pass-env".to_owned(),
                    format!("RUST_LOG={canary}"),
                ],
                vec![
                    "run-plan".to_owned(),
                    "plan.yaml".to_owned(),
                    "--pass-env".to_owned(),
                    "OPENAI_API_KEY".to_owned(),
                ],
                vec![
                    "run-plan".to_owned(),
                    "plan.yaml".to_owned(),
                    "--pass-secret-env".to_owned(),
                    format!("sk-live-{canary}"),
                ],
            ] {
                let err = parse_cli_args(&bad_args).err()?;
                assert!(
                    matches!(err, CliParseError::InvalidFlagValue { ref value, .. } if value == "<redacted>")
                );
                assert!(!err.to_string().contains(canary));
                assert!(!format!("{err:?}").contains(canary));
            }

            let mut too_many_run_ops = vec![
                "run".to_owned(),
                "--provider".to_owned(),
                "codex".to_owned(),
                "--goal".to_owned(),
                "ship".to_owned(),
            ];
            for idx in 0..=MAX_OPERATIONAL_ENV_VARS {
                too_many_run_ops.push("--pass-env".to_owned());
                too_many_run_ops.push(format!("APP_FLAG_{idx}"));
            }
            assert!(matches!(
                parse_cli_args(&too_many_run_ops),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-env", .. })
            ));

            let mut too_many_ops = vec!["run-plan".to_owned(), "plan.yaml".to_owned()];
            for idx in 0..=MAX_OPERATIONAL_ENV_VARS {
                too_many_ops.push("--pass-env".to_owned());
                too_many_ops.push(format!("APP_FLAG_{idx}"));
            }
            assert!(matches!(
                parse_cli_args(&too_many_ops),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-env", .. })
            ));

            let mut too_many_secs = vec!["run-plan".to_owned(), "plan.yaml".to_owned()];
            for idx in 0..=MAX_SECRET_ENV_VARS {
                too_many_secs.push("--pass-secret-env".to_owned());
                too_many_secs.push(format!("APP_KEY_{idx}"));
            }
            assert!(matches!(
                parse_cli_args(&too_many_secs),
                Err(CliParseError::InvalidFlagValue { flag: "--pass-secret-env", .. })
            ));

            assert!(usage_text().contains("--pass-env"));
            assert!(usage_text().contains("--pass-secret-env"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn accepts_a_duration_only_for_run_plan() -> Result<(), &'static str> {
        let args = ["run-plan", "plan.yaml", "--task-timeout", "PT45M"];
        let Ok(CliCommand::RunPlan(opts)) = parse_cli_args(args) else {
            return Err("valid --task-timeout was rejected");
        };
        assert_eq!(opts.task_timeout.map(|t| t.seconds().as_u16()), Some(2_700));
        assert!(usage_text().contains("--task-timeout"));
        assert!(usage_text().contains("PT1H"));
        assert!(parse_cli_args(["run", "--goal", "test", "--task-timeout", "PT1H"]).is_err());
        Ok(())
    }

    #[test]
    fn names_the_option_on_invalid_missing_or_duplicate_input() {
        for invalid in ["PT90M", "PT1H30M", "P1D", "PT0S", "500"] {
            let error = parse_cli_args(["run-plan", "plan.yaml", "--task-timeout", invalid])
                .expect_err("invalid duration");
            assert!(matches!(
                error,
                CliParseError::InvalidFlagValue { flag: "--task-timeout", .. }
            ));
            assert!(error.to_string().contains("PT20M30S"));
        }
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--task-timeout"]),
            Err(CliParseError::MissingFlagValue("--task-timeout")),
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--task-timeout", "--json"]),
            Err(CliParseError::MissingFlagValue("--task-timeout")),
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--task-timeout", "-PT1M"]),
            Err(CliParseError::MissingFlagValue("--task-timeout")),
        );
        assert_eq!(
            parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--task-timeout",
                "PT1H",
                "--task-timeout",
                "PT2M"
            ]),
            Err(CliParseError::DuplicateFlag("--task-timeout")),
        );
    }

    #[test]
    fn watch_help_describes_max_passes_and_periodic_probe_gating() {
        let watch_help = parse_cli_args(["watch", "--help"]);
        assert!(matches!(watch_help, Ok(CliCommand::Help(_))));
        let Ok(CliCommand::Help(help_text)) = watch_help else {
            return;
        };
        let text = help_text.as_str();
        let find_option_line = |flag: &str| -> Option<usize> {
            let mut offset = 0usize;
            for line in text.split_inclusive('\n') {
                let trimmed = line.trim_start();
                let indent = line.len() - trimmed.len();
                let matches_flag = trimmed
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\n', '\r']));
                if indent <= 6 && matches_flag {
                    return Some(offset);
                }
                offset += line.len();
            }
            None
        };
        let section_between = |start_flag: &str, end_flag: &str| -> String {
            let start = find_option_line(start_flag);
            assert!(start.is_some(), "missing {start_flag} option header in watch --help:\n{text}");
            let end = find_option_line(end_flag);
            assert!(end.is_some(), "missing {end_flag} option header in watch --help:\n{text}");
            let start = start.unwrap_or(0);
            let end = end.unwrap_or(text.len());
            assert!(
                start < end,
                "expected {start_flag} before {end_flag} in watch --help:\n{text}"
            );
            text[start..end].split_whitespace().collect::<Vec<_>>().join(" ")
        };

        let max_passes_help = section_between("--max-passes", "--continuous");
        assert!(
            max_passes_help.contains("Initial verification pass budget per commit"),
            "--max-passes help: {max_passes_help}"
        );
        assert!(
            max_passes_help.contains(
                "Periodic probes can exceed this budget when --max-passes is at least 2 and a DST pass is scheduled"
            ),
            "--max-passes help: {max_passes_help}"
        );
        assert!(
            max_passes_help.contains(
                "each configured periodic cadence (--cov-probe-every or --mutants-probe-every) replaces its corresponding initial budget selection independently"
            ),
            "--max-passes help: {max_passes_help}"
        );

        for (flag, next_flag, desc, probe_name, other_flag) in [
            (
                "--cov-probe-every",
                "--mutants-probe-every",
                "dst-cov plateau probe",
                "dst-cov",
                "--mutants-probe-every",
            ),
            (
                "--mutants-probe-every",
                "--max-window-budget-ms",
                "diff-scoped dst-mutants probe",
                "dst-mutants",
                "--cov-probe-every",
            ),
        ] {
            let section = section_between(flag, next_flag);
            assert!(
                section.contains(&format!(
                    "Periodic {desc} cadence in DST seed windows (1..=10000), due when the scheduled window (`completed_windows.saturating_add(1)`) is divisible by the cadence."
                )),
                "{flag} help: {section}"
            );
            assert!(
                section.contains(&format!(
                    "Replaces the initial budget selection for {probe_name} independently of {other_flag}, runs only in cycles that schedule a DST pass (skipped for --max-passes 1 or when seed windows are exhausted), and retries of a harness-failed or timed-out sweep can repeat due probes without advancing the cursor"
                )),
                "{flag} help: {section}"
            );
        }
    }
}

mod cli_env_passthrough {
    use super::*;

    #[test]
    fn canonicalizes_bounds_and_materializes_provider_scoped_policies() {
        let checked = (|| -> Option<()> {
            let empty = CliEnvPassthrough::empty();
            assert_eq!(empty, CliEnvPassthrough::default());
            assert!(empty.is_empty());
            assert_eq!(empty.operational_vars(), &[]);
            assert_eq!(empty.secret_vars(), &[]);
            assert_eq!(
                empty.for_provider(CliProviderKind::Agy),
                CliProviderKind::Agy.default_env_policy()
            );
            assert_eq!(
                empty.for_provider(CliProviderKind::Codex),
                CliProviderKind::Codex.default_env_policy()
            );

            let op_z = OperationalEnvVarName::try_new("Z_APP_FLAG").ok()?;
            let op_a = OperationalEnvVarName::try_new("A_APP_FLAG").ok()?;
            let sec_b = SecretEnvVarName::try_new("B_API_KEY").ok()?;
            let sec_a = SecretEnvVarName::try_new("A_API_KEY").ok()?;

            let only_op = CliEnvPassthrough::try_new(vec![op_z.clone()], Vec::new()).ok()?;
            assert!(!only_op.is_empty());

            let only_sec = CliEnvPassthrough::try_new(Vec::new(), vec![sec_a.clone()]).ok()?;
            assert!(!only_sec.is_empty());

            let passthrough = CliEnvPassthrough::try_new(
                vec![op_z.clone(), op_a.clone(), op_z.clone()],
                vec![sec_b.clone(), sec_a.clone(), sec_b.clone()],
            )
            .ok()?;
            assert!(!passthrough.is_empty());
            assert_eq!(passthrough.operational_vars(), &[op_a.clone(), op_z.clone()]);
            assert_eq!(passthrough.secret_vars(), &[sec_a.clone(), sec_b.clone()]);

            let agy_policy = passthrough.for_provider(CliProviderKind::Agy);
            let codex_policy = passthrough.for_provider(CliProviderKind::Codex);
            let codex_home = EnvVarName::try_new("CODEX_HOME").ok()?;
            assert!(!agy_policy.allows_env_var(&codex_home));
            assert!(codex_policy.allows_env_var(&codex_home));
            assert!(agy_policy.allows_env_var(op_a.as_env_var_name()));
            assert!(agy_policy.allows_env_var(sec_a.as_env_var_name()));
            assert!(codex_policy.allows_env_var(op_z.as_env_var_name()));
            assert!(codex_policy.allows_env_var(sec_b.as_env_var_name()));

            let too_many_ops: Vec<OperationalEnvVarName> = (0..=MAX_OPERATIONAL_ENV_VARS)
                .filter_map(|i| OperationalEnvVarName::try_new(format!("APP_OPT_{i}")).ok())
                .collect();
            assert_eq!(
                CliEnvPassthrough::try_new(too_many_ops, Vec::new()),
                Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: MAX_OPERATIONAL_ENV_VARS + 1,
                })
            );

            let too_many_secs: Vec<SecretEnvVarName> = (0..=MAX_SECRET_ENV_VARS)
                .filter_map(|i| SecretEnvVarName::try_new(format!("APP_KEY_{i}")).ok())
                .collect();
            assert_eq!(
                CliEnvPassthrough::try_new(Vec::new(), too_many_secs),
                Err(ChildEnvPolicyError::TooManySecretVars { actual: MAX_SECRET_ENV_VARS + 1 })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod requested_output_format_os {
    use super::*;

    #[test]
    fn detects_json_flag_before_double_dash_and_ignores_flag_values() {
        assert_eq!(
            super::super::requested_output_format_os(["status", "/missing", "--json"]),
            OutputFormat::Json
        );
        assert_eq!(
            super::super::requested_output_format_os(["status", "/missing"]),
            OutputFormat::Text
        );
        assert_eq!(
            super::super::requested_output_format_os(["run-plan", "--", "--json"]),
            OutputFormat::Text
        );
        assert_eq!(
            super::super::requested_output_format_os(["run", "--goal", "plain-value", "--json",]),
            OutputFormat::Json
        );
        assert_eq!(
            super::super::requested_output_format_os(["run", "--state-dir", "--json"]),
            OutputFormat::Json
        );
        assert_eq!(
            super::super::requested_output_format_os(["run", "--pass-env", "--json"]),
            OutputFormat::Json
        );
        assert_eq!(
            super::super::requested_output_format_os([
                "run",
                "--pass-secret-env",
                "OPENAI_API_KEY",
                "--json",
            ]),
            OutputFormat::Json
        );
        assert_eq!(
            super::super::requested_output_format_os(["run", "--goal", "ship"]),
            OutputFormat::Text
        );
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            let non_utf8 = OsString::from_vec(vec![0xff, 0xfe]);
            assert_eq!(
                super::super::requested_output_format_os([
                    OsString::from("status"),
                    non_utf8,
                    OsString::from("--json"),
                ]),
                OutputFormat::Json
            );
        }
        assert_eq!(
            super::super::requested_output_format_os([
                "run-plan",
                "plan.yaml",
                "--liveness-timeout-secs",
                "90",
                "--build-cache",
                "sccache",
                "--json",
            ]),
            OutputFormat::Json
        );
    }

    #[test]
    fn parses_run_plan_liveness_timeout_and_build_cache_flags_fail_closed() {
        let checked = (|| -> Option<()> {
            let parsed_sccache = parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--liveness-timeout-secs",
                "90",
                "--build-cache",
                "sccache",
            ])
            .ok()?;
            let CliCommand::RunPlan(opts) = parsed_sccache else {
                return None;
            };
            assert_eq!(
                opts.liveness_timeout_secs,
                Some(symbiote_adapter_cli::LivenessTimeoutSecs::const_new::<90>())
            );
            assert_eq!(opts.build_cache, symbiote_adapter_cli::SharedBuildCacheMode::Sccache);

            let parsed_target = parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--build-cache",
                "target-dir:/tmp/shared-target",
            ])
            .ok()?;
            let CliCommand::RunPlan(target_opts) = parsed_target else {
                return None;
            };
            assert_eq!(target_opts.liveness_timeout_secs, None);
            assert_eq!(
                target_opts.build_cache,
                symbiote_adapter_cli::SharedBuildCacheMode::SharedTargetDir(
                    symbiote_adapter_cli::WorkingDir::try_new("/tmp/shared-target".to_owned())
                        .ok()?
                )
            );

            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--liveness-timeout-secs", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--liveness-timeout-secs", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--liveness-timeout-secs", "3601"]),
                Err(CliParseError::InvalidFlagValue { flag: "--liveness-timeout-secs", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--build-cache", "unknown-cache"]),
                Err(CliParseError::InvalidFlagValue { flag: "--build-cache", .. })
            ));
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--liveness-timeout-secs", "--json"]),
                Err(CliParseError::MissingFlagValue("--liveness-timeout-secs"))
            );
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--build-cache", "--json"]),
                Err(CliParseError::MissingFlagValue("--build-cache"))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn parses_run_plan_gate_loop_flags_fail_closed() {
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--gate-cmd", "--json"]),
            Err(CliParseError::MissingFlagValue("--gate-cmd"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--gate-spec", "--json"]),
            Err(CliParseError::MissingFlagValue("--gate-spec"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--max-task-tries", "--json"]),
            Err(CliParseError::MissingFlagValue("--max-task-tries"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--gate-cmd", "-x"]),
            Err(CliParseError::MissingFlagValue("--gate-cmd"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--gate-spec", "-x"]),
            Err(CliParseError::MissingFlagValue("--gate-spec"))
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--max-task-tries", "-1"]),
            Err(CliParseError::MissingFlagValue("--max-task-tries"))
        );
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--gate-cmd", ""]),
            Err(CliParseError::InvalidFlagValue { flag: "--gate-cmd", .. })
        ));
        assert!(matches!(
            parse_cli_args(["run-plan", "plan.yaml", "--gate-spec", ""]),
            Err(CliParseError::InvalidFlagValue { flag: "--gate-spec", .. })
        ));
        assert!(matches!(
            parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--gate-cmd",
                "true",
                "--max-task-tries",
                "0"
            ]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-task-tries", .. })
        ));
        assert!(matches!(
            parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--gate-cmd",
                "true",
                "--max-task-tries",
                "9"
            ]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-task-tries", .. })
        ));
        let mut over_args: Vec<&str> = vec!["run-plan", "plan.yaml"];
        for _ in 0..=crate::MAX_GATE_COMMANDS {
            over_args.push("--gate-cmd");
            over_args.push("true");
        }
        assert!(matches!(
            parse_cli_args(over_args),
            Err(CliParseError::InvalidFlagValue { flag: "--gate-cmd", .. })
        ));
        assert_eq!(
            parse_cli_args([
                "run-plan",
                "plan.yaml",
                "--gate-cmd",
                "true",
                "--gate-spec",
                "/ext/gates.json"
            ]),
            Err(CliParseError::ConflictingFlags { first: "--gate-cmd", second: "--gate-spec" })
        );
        assert_eq!(
            parse_cli_args(["run-plan", "plan.yaml", "--max-task-tries", "2"]),
            Err(CliParseError::MissingRequiredFlag("--gate-cmd or --gate-spec"))
        );
    }

    #[test]
    fn parses_run_plan_gate_loop_flags_valid_combinations() {
        let cmd_default =
            parse_cli_args(["run-plan", "plan.yaml", "--gate-cmd", "cargo test"]).expect("cmd");
        assert!(matches!(
            cmd_default,
            CliCommand::RunPlan(ref opts)
                if opts.gate_config.as_ref().map(|c| c.max_tries)
                    == Some(symbiote_plan::MaxTaskTries::DEFAULT)
        ));

        let cmd_tries = parse_cli_args([
            "run-plan",
            "plan.yaml",
            "--gate-cmd",
            "cargo test",
            "--max-task-tries",
            "3",
        ])
        .expect("cmd tries");
        assert!(matches!(
            cmd_tries,
            CliCommand::RunPlan(ref opts)
                if opts.gate_config.as_ref().map(|c| c.max_tries.as_u8()) == Some(3)
        ));

        let spec_default =
            parse_cli_args(["run-plan", "plan.yaml", "--gate-spec", "/ext/g.json"]).expect("spec");
        assert!(matches!(
            spec_default,
            CliCommand::RunPlan(ref opts)
                if opts.gate_config.as_ref().map(|c| c.max_tries)
                    == Some(symbiote_plan::MaxTaskTries::DEFAULT)
        ));

        let spec_tries = parse_cli_args([
            "run-plan",
            "plan.yaml",
            "--gate-spec",
            "/ext/g.json",
            "--max-task-tries",
            "4",
        ])
        .expect("spec tries");
        assert!(matches!(
            spec_tries,
            CliCommand::RunPlan(ref opts)
                if opts.gate_config.as_ref().map(|c| c.max_tries.as_u8()) == Some(4)
        ));
    }

    #[test]
    fn parses_watch_flags_and_rejects_invalid_or_conflicting_combinations() {
        let def = parse_cli_args(["watch"]);
        assert!(matches!(
            def,
            Ok(CliCommand::Watch(ref opts))
                if opts.git_ref.as_str() == "main"
                    && opts.repo_path.as_str() == "."
                    && opts.cycle_limit == crate::WatchCycleLimit::UntilInterrupted
                    && opts.format == OutputFormat::Text
        ));

        let bounded = parse_cli_args([
            "watch",
            "--ref",
            "refs/heads/main",
            "--repo",
            "/tmp/r",
            "--scratch-dir",
            "/tmp/s",
            "--signal-log",
            "/tmp/s.jsonl",
            "--poll-ms",
            "100",
            "--pass-budget-secs",
            "60",
            "--dst-seeds",
            "5",
            "--max-passes",
            "4",
            "--continuous",
            "--cov-probe-every",
            "2",
            "--mutants-probe-every",
            "3",
            "--max-window-budget-ms",
            "5000",
            "--max-cycles",
            "3",
            "--json",
        ]);
        assert!(matches!(
            bounded,
            Ok(CliCommand::Watch(ref opts))
                if opts.git_ref.as_str() == "refs/heads/main"
                    && opts.max_passes.as_u8() == 4
                    && opts.exploration_mode == crate::WatchExplorationMode::Continuous
                    && opts.cov_probe_every == Some(crate::WatchProbeCadence::const_new::<2>())
                    && opts.mutants_probe_every == Some(crate::WatchProbeCadence::const_new::<3>())
                    && opts.max_window_budget_ms
                        == Some(crate::WatchWindowBudgetMs::const_new::<5_000>())
                    && opts.cycle_limit
                        == crate::WatchCycleLimit::Bounded(crate::WatchMaxCycles::const_new::<3>())
                    && opts.format == OutputFormat::Json
        ));

        let once = parse_cli_args(["watch", "--once"]);
        assert!(matches!(
            once,
            Ok(CliCommand::Watch(ref opts))
                if opts.cycle_limit == crate::WatchCycleLimit::Once
                    && opts.exploration_mode == crate::WatchExplorationMode::SinglePass
        ));
    }

    #[test]
    fn rejects_invalid_and_conflicting_watch_flags() {
        assert_eq!(
            parse_cli_args(["watch", "--once", "--max-cycles", "2"]),
            Err(CliParseError::ConflictingFlags { first: "--once", second: "--max-cycles" })
        );
        assert_eq!(
            parse_cli_args(["watch", "--once", "--continuous"]),
            Err(CliParseError::ConflictingFlags { first: "--once", second: "--continuous" })
        );
        assert!(matches!(
            parse_cli_args(["watch", "--ref", "a..b"]),
            Err(CliParseError::InvalidFlagValue { flag: "--ref", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--repo", ""]),
            Err(CliParseError::InvalidFlagValue { flag: "--repo", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--scratch-dir", ""]),
            Err(CliParseError::InvalidFlagValue { flag: "--scratch-dir", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--signal-log", ""]),
            Err(CliParseError::InvalidFlagValue { flag: "--signal-log", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--pass-budget-secs", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--pass-budget-secs", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--dst-seeds", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--dst-seeds", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--max-passes", "5"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-passes", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--max-cycles", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-cycles", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--max-passes", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-passes", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--cov-probe-every", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--cov-probe-every", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--mutants-probe-every", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--mutants-probe-every", .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--max-window-budget-ms", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--max-window-budget-ms", .. })
        ));

        for flag in [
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
        ] {
            assert_eq!(crate::cli::canonical_flag_name(flag), flag);
            let _ = crate::cli::value_taking_flag_name(flag);
        }
    }
}

mod review_flags {
    use symbiote_babl::WorkStratum;

    use super::*;

    #[test]
    fn parses_valid_review_invocations_and_rejects_invalid_or_missing_flags() {
        let minimal = parse_cli_args([
            "review",
            "--pack",
            "packs/babl-f.pack.yaml",
            "--rev",
            "main..HEAD",
            "--stratum",
            "L2",
        ]);
        assert!(matches!(
            minimal,
            Ok(CliCommand::Review(ref opts))
                if opts.pack.as_str() == "packs/babl-f.pack.yaml"
                    && opts.rev.to_string() == "main..HEAD"
                    && opts.stratum == WorkStratum::L2
                    && opts.output_log.is_none()
                    && opts.preferences.is_none()
                    && opts.format == OutputFormat::Text
        ));

        let full = parse_cli_args([
            "review",
            "--pack",
            "packs/babl-f.pack.yaml",
            "--rev",
            "origin/main~1..HEAD",
            "--stratum",
            "L4",
            "--output-log",
            "signals.jsonl",
            "--preferences",
            "spec/PREFERENCES.md",
            "--json",
        ]);
        assert!(matches!(
            full,
            Ok(CliCommand::Review(ref opts))
                if opts.output_log.as_ref().map(symbiote_babl_runner::review::SignalLogPath::as_str)
                    == Some("signals.jsonl")
                    && opts.preferences.as_ref().map(symbiote_babl_runner::review::PreferencesPath::as_str)
                        == Some("spec/PREFERENCES.md")
                    && opts.format == OutputFormat::Json
        ));

        assert_eq!(
            parse_cli_args(["review", "--rev", "main..HEAD", "--stratum", "L1"]),
            Err(CliParseError::MissingRequiredFlag("--pack"))
        );
        assert_eq!(
            parse_cli_args(["review", "--pack", "p.yaml", "--stratum", "L1"]),
            Err(CliParseError::MissingRequiredFlag("--rev"))
        );
        assert_eq!(
            parse_cli_args(["review", "--pack", "p.yaml", "--rev", "main..HEAD"]),
            Err(CliParseError::MissingRequiredFlag("--stratum"))
        );
    }

    #[test]
    fn rejects_invalid_review_flag_values_and_scans_json_flag() {
        for (bad_args, expected_flag) in [
            (vec!["review", "--pack", "   ", "--rev", "main..HEAD", "--stratum", "L1"], "--pack"),
            (vec!["review", "--pack", "p.yaml", "--rev", "HEAD", "--stratum", "L1"], "--rev"),
            (
                vec!["review", "--pack", "p.yaml", "--rev", "main..HEAD", "--stratum", "L9"],
                "--stratum",
            ),
            (
                vec![
                    "review",
                    "--pack",
                    "p.yaml",
                    "--rev",
                    "main..HEAD",
                    "--stratum",
                    "L1",
                    "--output-log",
                    "   ",
                ],
                "--output-log",
            ),
            (
                vec![
                    "review",
                    "--pack",
                    "p.yaml",
                    "--rev",
                    "main..HEAD",
                    "--stratum",
                    "L1",
                    "--preferences",
                    "   ",
                ],
                "--preferences",
            ),
        ] {
            let err = parse_cli_args(bad_args);
            assert!(
                matches!(err, Err(CliParseError::InvalidFlagValue { flag, .. }) if flag == expected_flag),
                "expected InvalidFlagValue({expected_flag}), got {err:?}"
            );
        }

        for flag in ["--pack", "--rev", "--stratum", "--output-log", "--preferences"] {
            assert_eq!(
                super::super::requested_output_format_os(["review", flag, "--json"]),
                OutputFormat::Json
            );
            assert_eq!(
                super::super::requested_output_format_os(["review", flag, "value"]),
                OutputFormat::Text
            );
        }
    }

    #[test]
    fn parses_babl_f_report_propose_and_decide_flags_and_rejects_partial_groups() {
        use symbiote_babl_runner::babl_f::{BablFCommand, BablFRecordMode};

        let report = parse_cli_args([
            "babl-f",
            "report",
            "--signal-log",
            "signals.jsonl",
            "--preferences",
            "spec/PREFERENCES.md",
            "--json",
        ]);
        assert!(matches!(
            report,
            Ok(CliCommand::BablF(BablFCommand::Report(ref opts)))
                if opts.signal_log.as_ref().map(symbiote_babl_runner::review::SignalLogPath::as_str)
                    == Some("signals.jsonl")
                    && opts.preferences.as_ref().map(symbiote_babl_runner::review::PreferencesPath::as_str)
                        == Some("spec/PREFERENCES.md")
                    && opts.format == OutputFormat::Json
        ));
        let report_default = parse_cli_args(["babl-f", "report", "--repo", "/tmp/repo"]);
        assert!(matches!(
            report_default,
            Ok(CliCommand::BablF(BablFCommand::Report(ref opts)))
                if opts.signal_log.is_none()
                    && opts.repo_path.as_str() == "/tmp/repo"
                    && opts.format == OutputFormat::Text
        ));
        let report_text = parse_cli_args(["babl-f", "report", "--signal-log", "signals.jsonl"]);
        assert!(matches!(
            report_text,
            Ok(CliCommand::BablF(BablFCommand::Report(ref opts)))
                if opts.format == OutputFormat::Text
        ));

        let propose_default = parse_cli_args(["babl-f", "propose"]);
        assert!(matches!(
            propose_default,
            Ok(CliCommand::BablF(BablFCommand::Propose(ref opts)))
                if opts.signal_log.is_none()
                    && opts.repo_path.as_str() == "."
                    && opts.record_mode == BablFRecordMode::DryRun
        ));
        let propose_dry = parse_cli_args(["babl-f", "propose", "--signal-log", "signals.jsonl"]);
        assert!(matches!(
            propose_dry,
            Ok(CliCommand::BablF(BablFCommand::Propose(ref opts)))
                if opts.record_mode == BablFRecordMode::DryRun
                    && opts.format == OutputFormat::Text
                    && opts.commit_oid.is_none()
        ));
        let propose_record = parse_cli_args([
            "babl-f",
            "propose",
            "--signal-log",
            "signals.jsonl",
            "--preferences",
            "spec/PREFERENCES.md",
            "--commit",
            "0123456789abcdef0123456789abcdef01234567",
            "--record",
            "--json",
        ]);
        assert!(matches!(
            propose_record,
            Ok(CliCommand::BablF(BablFCommand::Propose(ref opts)))
                if opts.record_mode == BablFRecordMode::AppendToLog
                    && opts.format == OutputFormat::Json
                    && opts.commit_oid.is_some()
        ));
    }

    #[test]
    fn parses_babl_f_decide_full_and_minimal_flags() {
        use symbiote_babl_runner::babl_f::BablFCommand;

        let decide_full = parse_cli_args([
            "babl-f",
            "decide",
            "--signal-log",
            "signals.jsonl",
            "--target",
            "13:1",
            "--verdict",
            "accept",
            "--rationale",
            "Promoted to boundary proof.",
            "--preferences",
            "spec/PREFERENCES.md",
            "--commit",
            "0123456789abcdef0123456789abcdef01234567",
            "--supersedes",
            "local:old-rule",
            "--winning-rule",
            "local:new-rule",
            "--yielding-rule",
            "local:old-rule",
            "--trade-off-why",
            "Stronger proof wins.",
            "--trade-off-context",
            "CI release gate.",
            "--replacement-layer",
            "boundary_proof",
            "--retired-layer",
            "guidance",
            "--mutants-tested",
            "4",
            "--mutants-killed",
            "4",
            "--json",
        ]);
        assert!(matches!(
            decide_full,
            Ok(CliCommand::BablF(BablFCommand::Decide(ref opts)))
                if opts.format == OutputFormat::Json
                    && opts.trade_off.is_some()
                    && opts.retirement_gate.is_some()
                    && opts.supersedes_rule.is_some()
        ));
        let decide_default_log = parse_cli_args([
            "babl-f",
            "decide",
            "--target",
            "13:1",
            "--verdict",
            "reject",
            "--rationale",
            "Keep existing rule.",
        ]);
        assert!(matches!(
            decide_default_log,
            Ok(CliCommand::BablF(BablFCommand::Decide(ref opts)))
                if opts.signal_log.is_none() && opts.repo_path.as_str() == "."
        ));
        let decide_min = parse_cli_args([
            "babl-f",
            "decide",
            "--signal-log",
            "signals.jsonl",
            "--target",
            "13:1",
            "--verdict",
            "reject",
            "--rationale",
            "Keep existing rule.",
        ]);
        assert!(matches!(
            decide_min,
            Ok(CliCommand::BablF(BablFCommand::Decide(ref opts)))
                if opts.format == OutputFormat::Text
                    && opts.trade_off.is_none()
                    && opts.retirement_gate.is_none()
        ));
    }

    #[test]
    fn rejects_partial_babl_f_trade_off_flag_groups() {
        let base = [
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
        ];
        for (extra, expected_missing) in [
            (
                ["--yielding-rule", "local:b", "--trade-off-why", "w", "--trade-off-context", "c"],
                "--winning-rule",
            ),
            (
                ["--winning-rule", "local:a", "--trade-off-why", "w", "--trade-off-context", "c"],
                "--yielding-rule",
            ),
            (
                [
                    "--winning-rule",
                    "local:a",
                    "--yielding-rule",
                    "local:b",
                    "--trade-off-context",
                    "c",
                ],
                "--trade-off-why",
            ),
            (
                ["--winning-rule", "local:a", "--yielding-rule", "local:b", "--trade-off-why", "w"],
                "--trade-off-context",
            ),
        ] {
            let mut argv: Vec<&str> = base.to_vec();
            argv.extend(extra);
            assert_eq!(
                parse_cli_args(argv),
                Err(CliParseError::MissingRequiredFlag(expected_missing))
            );
        }
    }

    #[test]
    fn rejects_partial_babl_f_retirement_gate_flag_groups() {
        let base = [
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
        ];
        for (extra, expected_missing) in [
            (
                ["--retired-layer", "guidance", "--mutants-tested", "2", "--mutants-killed", "2"],
                "--replacement-layer",
            ),
            (
                [
                    "--replacement-layer",
                    "boundary_proof",
                    "--mutants-tested",
                    "2",
                    "--mutants-killed",
                    "2",
                ],
                "--retired-layer",
            ),
            (
                [
                    "--replacement-layer",
                    "boundary_proof",
                    "--retired-layer",
                    "guidance",
                    "--mutants-killed",
                    "2",
                ],
                "--mutants-tested",
            ),
            (
                [
                    "--replacement-layer",
                    "boundary_proof",
                    "--retired-layer",
                    "guidance",
                    "--mutants-tested",
                    "2",
                ],
                "--mutants-killed",
            ),
        ] {
            let mut argv: Vec<&str> = base.to_vec();
            argv.extend(extra);
            assert_eq!(
                parse_cli_args(argv),
                Err(CliParseError::MissingRequiredFlag(expected_missing))
            );
        }
    }

    #[test]
    fn rejects_invalid_babl_f_flag_values_and_duplicates() {
        let base = [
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
        ];
        for (extra, expected_flag) in [
            (["--commit", "not-a-hex-oid"], "--commit"),
            (["--supersedes", "   "], "--supersedes"),
            (["--winning-rule", "   "], "--winning-rule"),
            (["--yielding-rule", "   "], "--yielding-rule"),
            (["--trade-off-why", "   "], "--trade-off-why"),
            (["--trade-off-context", "   "], "--trade-off-context"),
            (["--replacement-layer", "bogus"], "--replacement-layer"),
            (["--retired-layer", "bogus"], "--retired-layer"),
            (["--mutants-tested", "not-a-num"], "--mutants-tested"),
            (["--mutants-killed", "not-a-num"], "--mutants-killed"),
        ] {
            let mut argv: Vec<&str> = base.to_vec();
            argv.extend(extra);
            let err = parse_cli_args(argv);
            assert!(
                matches!(err, Err(CliParseError::InvalidFlagValue { flag, .. }) if flag == expected_flag),
                "expected InvalidFlagValue({expected_flag}), got {err:?}"
            );
        }
        for (argv, expected_flag) in [
            (
                [
                    "babl-f",
                    "decide",
                    "--signal-log",
                    "s.jsonl",
                    "--target",
                    "bad",
                    "--verdict",
                    "accept",
                    "--rationale",
                    "ok",
                ],
                "--target",
            ),
            (
                [
                    "babl-f",
                    "decide",
                    "--signal-log",
                    "s.jsonl",
                    "--target",
                    "1:1",
                    "--verdict",
                    "bogus",
                    "--rationale",
                    "ok",
                ],
                "--verdict",
            ),
            (
                [
                    "babl-f",
                    "decide",
                    "--signal-log",
                    "s.jsonl",
                    "--target",
                    "1:1",
                    "--verdict",
                    "accept",
                    "--rationale",
                    "   ",
                ],
                "--rationale",
            ),
        ] {
            assert!(matches!(
                parse_cli_args(argv),
                Err(CliParseError::InvalidFlagValue { flag, .. }) if flag == expected_flag
            ));
        }
        assert_eq!(
            parse_cli_args([
                "babl-f",
                "propose",
                "--signal-log",
                "s.jsonl",
                "--record",
                "--record",
            ]),
            Err(CliParseError::DuplicateFlag("--record"))
        );
    }

    #[test]
    fn scans_babl_f_json_flags_and_keeps_help_clean() {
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
            assert_eq!(
                super::super::requested_output_format_os(["babl-f", "decide", flag, "--json"]),
                OutputFormat::Json
            );
            assert_eq!(
                super::super::requested_output_format_os(["babl-f", "decide", flag, "value"]),
                OutputFormat::Text
            );
        }

        for help_args in [
            vec!["babl-f", "--help"],
            vec!["babl-f", "report", "--help"],
            vec!["babl-f", "propose", "--help"],
            vec!["babl-f", "decide", "--help"],
            vec!["babl-f", "backtest", "--help"],
        ] {
            let parsed = parse_cli_args(help_args);
            assert!(matches!(parsed, Ok(CliCommand::Help(ref h)) if !h.as_str().contains("::")));
        }
    }

    #[test]
    fn parses_babl_f_backtest_options_and_rejects_flag_conflicts() {
        let fix = "0123456789abcdef0123456789abcdef01234567";
        let minimal_default = parse_cli_args([
            "babl-f",
            "backtest",
            "--fix",
            fix,
            "--candidate",
            "clippy::unwrap_used",
        ]);
        assert!(matches!(
            minimal_default,
            Ok(CliCommand::BablF(symbiote_babl_runner::babl_f::BablFCommand::Backtest(ref opts)))
                if opts.signal_log.is_none()
        ));
        let minimal = parse_cli_args([
            "babl-f",
            "backtest",
            "--fix",
            fix,
            "--candidate",
            "clippy::unwrap_used",
            "--signal-log",
            "s.jsonl",
        ]);
        assert!(matches!(minimal, Ok(CliCommand::BablF(_))));

        let full_queue = parse_cli_args([
            "babl-f",
            "backtest",
            "--fix",
            fix,
            "--candidate",
            "clippy::unwrap_used",
            "--kind",
            "xtask-verify-check",
            "--rule-id",
            "rule:unwrap",
            "--repo",
            "/tmp/repo",
            "--scratch-dir",
            "/tmp/sc",
            "--signal-log",
            "s.jsonl",
            "--timeout-secs",
            "120",
            "--stratum",
            "L3",
            "--crate",
            "symbiote-babl",
            "--tag",
            "@BABL-21",
            "--burndown",
            "queue-plan-task",
            "--plan-file",
            "plan.yaml",
            "--json",
        ]);
        assert!(matches!(full_queue, Ok(CliCommand::BablF(_))));

        let full_draft = parse_cli_args([
            "babl-f",
            "backtest",
            "--fix",
            fix,
            "--candidate",
            "rule.yml",
            "--kind",
            "ast-grep-rule",
            "--signal-log",
            "s.jsonl",
            "--burndown",
            "draft-branch",
            "--draft-branch",
            "draft/fix-1",
            "--autofix-tool",
            "ast-grep-rewrite",
        ]);
        assert!(matches!(full_draft, Ok(CliCommand::BablF(_))));
    }

    #[test]
    fn rejects_babl_f_backtest_flag_conflicts() {
        let fix = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            parse_cli_args([
                "babl-f",
                "backtest",
                "--fix",
                fix,
                "--candidate",
                "c",
                "--signal-log",
                "s.jsonl",
                "--plan-file",
                "plan.yaml",
            ]),
            Err(CliParseError::ConflictingFlags { first: "--plan-file", second: "--burndown" })
        );
        assert_eq!(
            parse_cli_args([
                "babl-f",
                "backtest",
                "--fix",
                fix,
                "--candidate",
                "c",
                "--signal-log",
                "s.jsonl",
                "--draft-branch",
                "draft/x",
            ]),
            Err(CliParseError::ConflictingFlags { first: "--draft-branch", second: "--burndown" })
        );
        assert_eq!(
            parse_cli_args([
                "babl-f",
                "backtest",
                "--fix",
                fix,
                "--candidate",
                "c",
                "--signal-log",
                "s.jsonl",
                "--autofix-tool",
                "clippy-fix",
            ]),
            Err(CliParseError::ConflictingFlags { first: "--autofix-tool", second: "--burndown" })
        );
        assert_eq!(
            parse_cli_args([
                "babl-f",
                "backtest",
                "--fix",
                fix,
                "--candidate",
                "c",
                "--signal-log",
                "s.jsonl",
                "--burndown",
                "draft-branch",
            ]),
            Err(CliParseError::MissingRequiredFlag("--draft-branch"))
        );
    }

    #[test]
    fn rejects_invalid_babl_f_backtest_flag_values() {
        let fix = "0123456789abcdef0123456789abcdef01234567";
        let cases: &[(&[&str], &str)] = &[
            (&["--fix", "bad", "--candidate", "c"], "--fix"),
            (&["--fix", fix, "--candidate", " "], "--candidate"),
            (&["--fix", fix, "--candidate", "c", "--kind", "bad"], "--kind"),
            (&["--fix", fix, "--candidate", "c", "--rule-id", " "], "--rule-id"),
            (&["--fix", fix, "--candidate", "c", "--timeout-secs", "0"], "--timeout-secs"),
            (&["--fix", fix, "--candidate", "c", "--crate", "BadCrate"], "--crate"),
            (
                &[
                    "--fix",
                    fix,
                    "--candidate",
                    "c",
                    "--crate",
                    "symbiote-babl",
                    "--crate",
                    "symbiote-babl",
                ],
                "--crate",
            ),
            (&["--fix", fix, "--candidate", "c", "--tag", "bad"], "--tag"),
            (
                &["--fix", fix, "--candidate", "c", "--tag", "@BABL-21", "--tag", "@BABL-21"],
                "--tag",
            ),
            (&["--fix", fix, "--candidate", "c", "--burndown", "bad"], "--burndown"),
            (
                &[
                    "--fix",
                    fix,
                    "--candidate",
                    "c",
                    "--burndown",
                    "queue-plan-task",
                    "--plan-file",
                    " ",
                ],
                "--plan-file",
            ),
            (
                &[
                    "--fix",
                    fix,
                    "--candidate",
                    "c",
                    "--burndown",
                    "draft-branch",
                    "--draft-branch",
                    " ",
                ],
                "--draft-branch",
            ),
            (
                &[
                    "--fix",
                    fix,
                    "--candidate",
                    "c",
                    "--burndown",
                    "draft-branch",
                    "--draft-branch",
                    "draft/x",
                    "--autofix-tool",
                    "bad",
                ],
                "--autofix-tool",
            ),
        ];
        for (extra, expected_flag) in cases {
            let mut argv = vec!["babl-f", "backtest", "--signal-log", "s.jsonl"];
            argv.extend_from_slice(extra);
            assert!(matches!(
                parse_cli_args(argv),
                Err(CliParseError::InvalidFlagValue { flag, .. }) if flag == *expected_flag
            ));
        }
    }
}
