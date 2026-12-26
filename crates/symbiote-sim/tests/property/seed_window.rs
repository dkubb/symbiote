use std::env;
use std::ffi::OsString;
use std::fs;
use std::num::{NonZeroU8, NonZeroU32};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use proptest::prelude::*;
use symbiote_runtime::ManualClock;
use symbiote_sim::{
    DST_CONFLUENCE_TRIALS_ENV, DST_SEED_COUNT_ENV, DST_START_SEED_ENV, MAX_DST_CONFLUENCE_TRIALS,
    MAX_DST_SEED_COUNT, MAX_REPORTED_DST_FAILURES, RequestedSeedWindow, SeedWindowFailures,
    SeedWindowReceiptStatus, run_seed_window_track_with_env,
};

static PROP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn clone_value<T: Clone>(value: &T) -> T {
    value.clone()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn parse_try_new_and_env_roundtrip_preserve_all_bounds(
        start in 0u64..1_000_000,
        count in 1u32..=MAX_DST_SEED_COUNT,
        trials in 1u8..=MAX_DST_CONFLUENCE_TRIALS,
    ) {
        prop_assert_eq!(RequestedSeedWindow::parse(None, None, None), Ok(RequestedSeedWindow::DEFAULT));
        prop_assert_eq!(
            RequestedSeedWindow::from_env_with(|_| Err(env::VarError::NotPresent)),
            Ok(RequestedSeedWindow::DEFAULT)
        );
        prop_assert!(RequestedSeedWindow::from_env().is_ok());

        let start_s = start.to_string();
        let count_s = count.to_string();
        let trials_s = trials.to_string();
        let parsed = RequestedSeedWindow::parse(Some(&start_s), Some(&count_s), Some(&trials_s));
        prop_assert!(parsed.is_ok());
        if let Ok(window) = parsed {
            prop_assert_eq!(window.start(), start);
            prop_assert_eq!(window.count().get(), count);
            prop_assert_eq!(window.trials().get(), trials);
            prop_assert_eq!(window, clone_value(&window));
            let window_dbg = format!("{window:?}");
            prop_assert!(window_dbg.contains(&start_s));
            prop_assert_eq!(
                window.format_receipt(17, SeedWindowReceiptStatus::Passed),
                format!("start_seed={start} seeds={count} trials={trials} elapsed_ms=17 status=passed\n")
            );
            prop_assert_eq!(
                window.format_receipt(17, SeedWindowReceiptStatus::Failed),
                format!("start_seed={start} seeds={count} trials={trials} elapsed_ms=17 status=failed\n")
            );
            prop_assert_eq!(
                SeedWindowReceiptStatus::Passed,
                clone_value(&SeedWindowReceiptStatus::Passed)
            );
            prop_assert_ne!(SeedWindowReceiptStatus::Passed, SeedWindowReceiptStatus::Failed);
            let status_dbg = format!("{:?}", SeedWindowReceiptStatus::Failed);
            prop_assert!(status_dbg.contains("Failed"));
            let env_window = RequestedSeedWindow::from_env_with(|name| match name {
                DST_START_SEED_ENV => Ok(start_s.clone()),
                DST_SEED_COUNT_ENV => Ok(count_s.clone()),
                DST_CONFLUENCE_TRIALS_ENV => Ok(trials_s.clone()),
                _ => Err(env::VarError::NotPresent),
            });
            prop_assert_eq!(env_window, Ok(window));
        }

        // Partial, malformed, out-of-range, overflow, and non-UTF-8 inputs all fail closed.
        let over_count = (MAX_DST_SEED_COUNT + 1).to_string();
        let over_trials = (MAX_DST_CONFLUENCE_TRIALS + 1).to_string();
        let max_u64 = u64::MAX.to_string();
        for (s, c, t) in [
            (Some("1"), None, None),
            (None, Some("1"), Some("1")),
            (Some("bad"), Some("1"), Some("1")),
            (Some("1"), Some("0"), Some("1")),
            (Some("1"), Some(over_count.as_str()), Some("1")),
            (Some("1"), Some("1"), Some("0")),
            (Some("1"), Some("1"), Some(over_trials.as_str())),
            (Some(max_u64.as_str()), Some("2"), Some("1")),
        ] {
            prop_assert!(RequestedSeedWindow::parse(s, c, t).is_err());
        }
        prop_assert!(RequestedSeedWindow::parse(Some(max_u64.as_str()), Some("1"), Some("1")).is_ok());

        for bad_var in [DST_START_SEED_ENV, DST_SEED_COUNT_ENV, DST_CONFLUENCE_TRIALS_ENV] {
            let err = RequestedSeedWindow::from_env_with(|name| {
                if name == bad_var {
                    Err(env::VarError::NotUnicode(OsString::from("bad")))
                } else {
                    Err(env::VarError::NotPresent)
                }
            });
            prop_assert!(err.is_err());
        }
    }

    #[test]
    fn run_seeds_and_track_runner_execute_exact_window_and_handle_all_outcomes(
        start in 1u64..10_000,
        count in 1u32..=10,
        trials in 1u8..=8,
        step_ms in 1u64..25,
    ) {
        let Some(nz_count) = NonZeroU32::new(count) else {
            return Ok(());
        };
        let Some(nz_trials) = NonZeroU8::new(trials) else {
            return Ok(());
        };
        let Ok(window) = RequestedSeedWindow::try_new(start, nz_count, nz_trials) else {
            return Ok(());
        };
        let clock = ManualClock::new();

        // Every seed runs once with requested trials and exact elapsed_ms via ClockPort.
        let seen = Mutex::new(Vec::new());
        let ok_run = window.run_seeds("prop_ok", &clock, |seed, tr| {
            let _ = clock.advance(Duration::from_millis(step_ms));
            seen.lock().map(|mut v| v.push((seed, tr))).map_err(|e| e.to_string())
        });
        prop_assert_eq!(ok_run.executed, count);
        prop_assert_eq!(ok_run.failed_seeds, 0);
        prop_assert_eq!(ok_run.elapsed_ms, u64::from(count) * step_ms);
        prop_assert!(ok_run.lines.is_empty());
        let ok_dbg = format!("{ok_run:?}");
        prop_assert!(ok_dbg.contains("executed"));
        prop_assert_eq!(
            ok_run,
            SeedWindowFailures {
                executed: count,
                elapsed_ms: u64::from(count) * step_ms,
                ..SeedWindowFailures::default()
            }
        );
        prop_assert_ne!(
            SeedWindowFailures::default(),
            SeedWindowFailures { executed: count, ..SeedWindowFailures::default() }
        );
        let mut recorded = seen.into_inner().unwrap_or_default();
        recorded.sort_unstable();
        let expected: Vec<(u64, usize)> =
            (start..start + u64::from(count)).map(|s| (s, usize::from(trials))).collect();
        prop_assert_eq!(recorded, expected);

        // Failing, panicking, flaky, and capped failure paths.
        let err_run = window.run_seeds("prop_err", &clock, |seed, _| {
            if seed == start {
                Err("err".to_owned())
            } else {
                std::panic::resume_unwind(Box::new("panic"))
            }
        });
        prop_assert_eq!(err_run.executed, count);
        prop_assert_eq!(err_run.failed_seeds, usize::try_from(count).unwrap_or(0));
        prop_assert_eq!(
            err_run.lines.len(),
            usize::try_from(count).unwrap_or(0).min(MAX_REPORTED_DST_FAILURES)
        );
        prop_assert!(err_run.lines[0].contains(" repeats=true "));

        let once_counter = AtomicU32::new(0);
        let flaky = RequestedSeedWindow::DEFAULT.run_seeds("prop_flaky", &clock, |seed, _| {
            if seed == 1 && once_counter.fetch_add(1, Ordering::Relaxed) == 0 {
                Err("transient".to_owned())
            } else {
                Ok(())
            }
        });
        prop_assert_eq!(flaky.failed_seeds, 1);
        prop_assert!(flaky.lines[0].contains(" repeats=false "));

        // Track runner with receipts, without receipts, process env, and error paths.
        let seq = PROP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("symbiote-sim-seed-window-prop-{}-{seq}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        prop_assert!(fs::create_dir_all(&dir).is_ok());

        let start_s = start.to_string();
        let count_s = count.to_string();
        let trials_s = trials.to_string();
        let lookup = |name: &str| match name {
            DST_START_SEED_ENV => Ok(start_s.clone()),
            DST_SEED_COUNT_ENV => Ok(count_s.clone()),
            DST_CONFLUENCE_TRIALS_ENV => Ok(trials_s.clone()),
            _ => Err(env::VarError::NotPresent),
        };

        prop_assert_eq!(
            run_seed_window_track_with_env(
                lookup,
                Some(&dir),
                "prop_track",
                &clock,
                |_, _| {
                    let _ = clock.advance(Duration::from_millis(step_ms));
                    Ok(())
                },
                |_| Ok(()),
            ),
            Ok(())
        );
        let written = fs::read_to_string(dir.join("prop_track.receipt")).ok();
        prop_assert_eq!(
            written,
            Some(window.format_receipt(u64::from(count) * step_ms, SeedWindowReceiptStatus::Passed))
        );
        prop_assert_eq!(
            run_seed_window_track_with_env(
                lookup,
                None,
                "prop_track",
                &clock,
                |_, _| Ok(()),
                |_| Ok(()),
            ),
            Ok(())
        );
        let bad_env = run_seed_window_track_with_env(
            |name| match name {
                DST_START_SEED_ENV => Ok("1".to_owned()),
                _ => Err(env::VarError::NotPresent),
            },
            Some(&dir),
            "prop_bad_env",
            &clock,
            |_, _| Ok(()),
            |_| Ok(()),
        );
        prop_assert!(bad_env.is_err());
        prop_assert!(!dir.join("prop_bad_env.receipt").exists());
        prop_assert!(
            run_seed_window_track_with_env(
                lookup,
                Some(&dir),
                "prop_seed_fail",
                &clock,
                |_, _| Err("seed fail".to_owned()),
                |_| Ok(()),
            )
            .is_err()
        );
        prop_assert_eq!(
            fs::read_to_string(dir.join("prop_seed_fail.receipt")).ok(),
            Some(window.format_receipt(0, SeedWindowReceiptStatus::Failed))
        );
        prop_assert!(
            run_seed_window_track_with_env(
                lookup,
                None,
                "prop_seed_fail_none",
                &clock,
                |_, _| Err("seed fail".to_owned()),
                |_| Ok(()),
            )
            .is_err()
        );
        prop_assert!(
            run_seed_window_track_with_env(
                lookup,
                Some(&dir),
                "prop_window_fail",
                &clock,
                |_, _| Ok(()),
                |_| Err("window fail".to_owned()),
            )
            .is_err()
        );
        prop_assert_eq!(
            fs::read_to_string(dir.join("prop_window_fail.receipt")).ok(),
            Some(window.format_receipt(0, SeedWindowReceiptStatus::Failed))
        );
        let missing = dir.join("missing");
        prop_assert!(
            run_seed_window_track_with_env(
                lookup,
                Some(&missing),
                "prop_io_fail",
                &clock,
                |_, _| Ok(()),
                |_| Ok(()),
            )
            .is_err()
        );
        prop_assert!(
            run_seed_window_track_with_env(
                lookup,
                Some(&missing),
                "prop_seed_io_fail",
                &clock,
                |_, _| Err("seed fail".to_owned()),
                |_| Ok(()),
            )
            .is_err()
        );
        prop_assert!(
            run_seed_window_track_with_env(
                lookup,
                Some(&missing),
                "prop_window_io_fail",
                &clock,
                |_, _| Ok(()),
                |_| Err("window fail".to_owned()),
            )
            .is_err()
        );
        drop(fs::remove_dir_all(&dir));
    }
}

#[cfg(all(unix, feature = "file-store"))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    /// A pipe can't be synced, so the result of a sync tells whether it was a real one.
    #[test]
    fn no_seed_of_any_window_waits_for_a_real_disk_sync(
        start in 0u64..1_000_000,
        count in 1u32..=8,
        syncs in 1usize..=4,
    ) {
        let (_reader, writer) = std::io::pipe().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let pipe = fs::File::from(std::os::fd::OwnedFd::from(writer));
        let count = NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN);
        let window = RequestedSeedWindow::try_new(start, count, NonZeroU8::MIN);
        let window = window.map_err(TestCaseError::fail)?;
        let failures = window.run_seeds("syncs", &ManualClock::new(), |_seed, _trials| {
            for _ in 0..syncs {
                symbiote_runtime::sync_probe::sync_all(&pipe).map_err(|err| err.to_string())?;
            }
            Ok(())
        });
        prop_assert_eq!((failures.executed, failures.failed_seeds), (count.get(), 0));
        prop_assert!(symbiote_runtime::sync_probe::sync_all(&pipe).is_err());
    }
}
