use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;

use proptest::prelude::*;

use super::{
    DEFAULT_START_SEED, DST_TEST_PACKAGE, ISOLATED_TARGET_SUBDIR, build_dst_command_spec,
    format_command_spec, parse_args, run, run_with_program,
};
use crate::domain::{
    DstConfluenceTrials, DstSweepProfile, MAX_DST_CONFLUENCE_TRIALS, MAX_DST_SEED_COUNT,
};

struct FailOnLine {
    fail_line: usize,
    lines_seen: usize,
}

impl io::Write for FailOnLine {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.lines_seen >= self.fail_line {
            return Err(io::Error::other("injected write error"));
        }
        for &b in buf {
            if b == b'\n' {
                self.lines_seen += 1;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn parse_args_and_command_spec_preserve_all_bounds_and_reject_invalid_flags(
        profile_idx in 0usize..3,
        start_seed in 0u64..100_000,
        seeds in 1u32..=MAX_DST_SEED_COUNT,
        trials in 1u8..=MAX_DST_CONFLUENCE_TRIALS,
        use_equals in any::<bool>(),
        with_filter in any::<bool>(),
        dry_run in any::<bool>(),
    ) {
        let profile = DstSweepProfile::members()[profile_idx];

        // Defaults when no args passed
        let def = parse_args(&[]);
        prop_assert!(def.is_ok());
        if let Ok(cfg) = def {
            prop_assert_eq!(cfg.profile, DstSweepProfile::Deep);
            prop_assert_eq!(cfg.start_seed, DEFAULT_START_SEED);
            prop_assert_eq!(cfg.seeds, DstSweepProfile::Deep.default_seed_count());
            prop_assert_eq!(cfg.trials, DstConfluenceTrials::default_trials());
            prop_assert!(cfg.filter.is_none());
            prop_assert!(!cfg.dry_run);
        }

        // Valid full flag combinations in both `--flag val` and `--flag=val` styles
        let mut args = Vec::new();
        if use_equals {
            args.push(format!("--profile={}", profile.as_str()));
            args.push(format!("--start-seed={start_seed}"));
            args.push(format!("--seeds={seeds}"));
            args.push(format!("--trials={trials}"));
            if with_filter {
                args.push("--filter=test(oracle)".to_owned());
            }
        } else {
            args.extend([
                "--profile".to_owned(),
                profile.as_str().to_owned(),
                "--start-seed".to_owned(),
                start_seed.to_string(),
                "--seeds".to_owned(),
                seeds.to_string(),
                "--trials".to_owned(),
                trials.to_string(),
            ]);
            if with_filter {
                args.extend(["--filter".to_owned(), "test(oracle)".to_owned()]);
            }
        }
        if dry_run {
            args.push("--dry-run".to_owned());
        }

        let parsed = parse_args(&args);
        prop_assert!(parsed.is_ok());
        if let Ok(cfg) = parsed {
            prop_assert_eq!(cfg.profile, profile);
            prop_assert_eq!(cfg.start_seed, start_seed);
            prop_assert_eq!(cfg.seeds.as_u32(), seeds);
            prop_assert_eq!(cfg.trials.as_u8(), trials);
            prop_assert_eq!(cfg.filter.is_some(), with_filter);
            prop_assert_eq!(cfg.dry_run, dry_run);

            let isolated = Path::new("/tmp/repo/target").join(ISOLATED_TARGET_SUBDIR);
            let spec = build_dst_command_spec(
                OsStr::new("cargo"),
                &isolated,
                &cfg,
                &[(OsString::from("EXTRA"), OsString::from("1"))],
            );
            let formatted = format_command_spec(&spec);
            prop_assert!(formatted.contains(DST_TEST_PACKAGE));
            prop_assert_eq!(formatted.contains("--run-ignored all"), profile.runs_ignored());
            prop_assert_eq!(formatted.contains("-E test(oracle)"), with_filter);
            prop_assert!(spec.envs.iter().any(|(k, v)| k == "EXTRA" && v == "1"));
        }

        // Invalid values, missing values, duplicates, and unknown flags all fail closed
        let invalid_cases: &[&[&str]] = &[
            &["--profile", "nope"],
            &["--profile"],
            &["--profile=deep", "--profile=full"],
            &["--start-seed", "abc"],
            &["--start-seed"],
            &["--start-seed=1", "--start-seed=2"],
            &["--seeds", "abc"],
            &["--seeds", "0"],
            &["--seeds", "100001"],
            &["--seeds"],
            &["--seeds=1", "--seeds=2"],
            &["--trials", "abc"],
            &["--trials", "0"],
            &["--trials", "65"],
            &["--trials"],
            &["--trials=1", "--trials=2"],
            &["--filter", "-bad"],
            &["--filter"],
            &["--filter=a", "--filter=b"],
            &["--unknown"],
        ];
        for case in invalid_cases {
            let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            prop_assert!(parse_args(&owned).is_err());
        }
    }

    #[test]
    fn run_and_run_with_program_handle_dry_run_io_errors_and_child_exit_codes(
        seed in 1u64..1000,
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "xtask-dst-prop-{}-{seed}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(&tmp).is_ok());

        // run() with --dry-run succeeds; invalid arg fails
        let dry_args = vec!["--dry-run".to_owned(), format!("--start-seed={seed}")];
        prop_assert!(run(&tmp, &dry_args).is_ok());
        prop_assert!(run(&tmp, &["--bad".to_owned()]).is_err());

        // Write errors on header (before line 0) and dry-run plan (after line 1)
        let mut fail_header = FailOnLine { fail_line: 0, lines_seen: 0 };
        prop_assert!(run_with_program(&tmp, &dry_args, OsStr::new("cargo"), &[], &mut fail_header).is_err());
        let mut fail_plan = FailOnLine { fail_line: 1, lines_seen: 0 };
        prop_assert!(run_with_program(&tmp, &dry_args, OsStr::new("cargo"), &[], &mut fail_plan).is_err());

        // Real subprocess execution: Ok (`true`), non-zero (`false`), spawn error (missing program)
        let mut buf = Vec::new();
        let live_args = vec!["--profile=bounded".to_owned(), "--seeds=1".to_owned()];
        prop_assert!(run_with_program(&tmp, &live_args, OsStr::new("true"), &[], &mut buf).is_ok());
        prop_assert!(run_with_program(&tmp, &live_args, OsStr::new("false"), &[], &mut buf).is_err());
        prop_assert!(
            run_with_program(
                &tmp,
                &live_args,
                OsStr::new("/nonexistent/symbiote-missing-cargo-bin"),
                &[],
                &mut buf,
            )
            .is_err()
        );

        drop(fs::remove_dir_all(&tmp));
    }
}
