use std::env;
use std::ffi::OsString;
use std::fs;
use std::num::{NonZeroU8, NonZeroU32};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use symbiote_runtime::ManualClock;
use symbiote_sim::{
    DST_CONFLUENCE_TRIALS_ENV, DST_SEED_COUNT_ENV, DST_START_SEED_ENV, MAX_DST_CONFLUENCE_TRIALS,
    MAX_DST_SEED_COUNT, MAX_REPORTED_DST_FAILURES, RequestedSeedWindow, SeedWindowFailures,
    SeedWindowReceiptStatus, run_seed_window_track_with_env,
};

static UNIT_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(label: &str) -> Result<std::path::PathBuf, String> {
    let seq = UNIT_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir()
        .join(format!("symbiote-sim-seed-window-unit-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&path));
    fs::create_dir_all(&path).map_err(|err| err.to_string())?;
    Ok(path)
}

fn make_window(start: u64, count: u32, trials: u8) -> Result<RequestedSeedWindow, String> {
    let count = NonZeroU32::new(count).ok_or_else(|| "count must be non-zero".to_owned())?;
    let trials = NonZeroU8::new(trials).ok_or_else(|| "trials must be non-zero".to_owned())?;
    RequestedSeedWindow::try_new(start, count, trials)
}

fn clone_value<T: Clone>(value: &T) -> T {
    value.clone()
}

#[test]
fn parses_valid_windows_and_accessors_match_bounds() -> Result<(), String> {
    assert_eq!(RequestedSeedWindow::parse(None, None, None), Ok(RequestedSeedWindow::DEFAULT));
    assert_eq!(RequestedSeedWindow::DEFAULT.start(), 1);
    assert_eq!(RequestedSeedWindow::DEFAULT.count().get(), 2);
    assert_eq!(RequestedSeedWindow::DEFAULT.trials().get(), 1);

    let parsed = RequestedSeedWindow::parse(Some("5000"), Some("25"), Some("8"))?;
    assert_eq!(parsed.start(), 5000);
    assert_eq!(parsed.count().get(), 25);
    assert_eq!(parsed.trials().get(), 8);
    assert_eq!(
        parsed.format_receipt(42, SeedWindowReceiptStatus::Passed),
        "start_seed=5000 seeds=25 trials=8 elapsed_ms=42 status=passed\n"
    );
    assert_eq!(
        parsed.format_receipt(42, SeedWindowReceiptStatus::Failed),
        "start_seed=5000 seeds=25 trials=8 elapsed_ms=42 status=failed\n"
    );
    assert_eq!(SeedWindowReceiptStatus::Passed.as_str(), "passed");
    assert_eq!(SeedWindowReceiptStatus::Failed.as_str(), "failed");
    assert_eq!(SeedWindowReceiptStatus::Passed, clone_value(&SeedWindowReceiptStatus::Passed));
    assert_ne!(SeedWindowReceiptStatus::Passed, SeedWindowReceiptStatus::Failed);
    assert!(format!("{:?}", SeedWindowReceiptStatus::Failed).contains("Failed"));
    assert_eq!(parsed, clone_value(&parsed));
    assert_ne!(parsed, RequestedSeedWindow::DEFAULT);
    assert!(format!("{parsed:?}").contains("5000"));
    assert!(format!("{:?}", SeedWindowFailures::default()).contains("executed"));
    assert_ne!(
        SeedWindowFailures::default(),
        SeedWindowFailures { executed: 1, ..SeedWindowFailures::default() }
    );

    let max_window = RequestedSeedWindow::parse(
        Some("0"),
        Some(&MAX_DST_SEED_COUNT.to_string()),
        Some(&MAX_DST_CONFLUENCE_TRIALS.to_string()),
    )?;
    assert_eq!(max_window.count().get(), MAX_DST_SEED_COUNT);
    assert_eq!(max_window.trials().get(), MAX_DST_CONFLUENCE_TRIALS);

    let last_seed = RequestedSeedWindow::parse(Some(&u64::MAX.to_string()), Some("1"), Some("1"))?;
    assert_eq!(last_seed.start(), u64::MAX);
    assert_eq!(last_seed.count().get(), 1);
    Ok(())
}

#[test]
fn rejects_partial_malformed_out_of_range_and_non_unicode_windows() {
    for (start, count, trials, expected_fragment) in [
        (Some("1"), None, None, "set all of"),
        (None, Some("1"), Some("1"), "set all of"),
        (Some("1"), Some("1"), None, "set all of"),
        (Some("-1"), Some("1"), Some("1"), DST_START_SEED_ENV),
        (Some(""), Some("1"), Some("1"), DST_START_SEED_ENV),
        (Some("1"), Some("0"), Some("1"), DST_SEED_COUNT_ENV),
        (Some("1"), Some("100001"), Some("1"), "more than 100000"),
        (Some("1"), Some("1"), Some("0"), DST_CONFLUENCE_TRIALS_ENV),
        (Some("1"), Some("1"), Some("65"), "more than 64"),
        (Some("18446744073709551615"), Some("2"), Some("1"), "passes the last seed"),
    ] {
        let res = RequestedSeedWindow::parse(start, count, trials);
        assert!(
            res.as_ref().is_err_and(|msg| msg.contains(expected_fragment)),
            "expected `{expected_fragment}` for {start:?} {count:?} {trials:?}, got {res:?}"
        );
    }

    assert_eq!(
        RequestedSeedWindow::from_env_with(|_| Err(env::VarError::NotPresent)),
        Ok(RequestedSeedWindow::DEFAULT)
    );
    let from_map = RequestedSeedWindow::from_env_with(|name| match name {
        DST_START_SEED_ENV => Ok("42".to_owned()),
        DST_SEED_COUNT_ENV => Ok("3".to_owned()),
        DST_CONFLUENCE_TRIALS_ENV => Ok("2".to_owned()),
        _ => Err(env::VarError::NotPresent),
    });
    assert_eq!(from_map, make_window(42, 3, 2));

    for bad_var in [DST_START_SEED_ENV, DST_SEED_COUNT_ENV, DST_CONFLUENCE_TRIALS_ENV] {
        let res = RequestedSeedWindow::from_env_with(|name| {
            if name == bad_var {
                Err(env::VarError::NotUnicode(OsString::from("bad")))
            } else {
                Err(env::VarError::NotPresent)
            }
        });
        assert!(res.as_ref().is_err_and(|msg| msg.contains(bad_var)));
    }

    assert!(RequestedSeedWindow::from_env().is_ok());
}

#[test]
fn runs_seeds_reports_failures_repeats_panics_and_limits_output() -> Result<(), String> {
    let clock = ManualClock::new();

    // Runs every seed once with exact trials and measures elapsed_ms via ClockPort.
    let calls = Mutex::new(Vec::new());
    let passed = make_window(5000, 12, 8)?.run_seeds("planted", &clock, |seed, trials| {
        let _ = clock.advance(Duration::from_millis(10));
        calls.lock().map(|mut guard| guard.push((seed, trials))).map_err(|err| err.to_string())
    });
    assert_eq!(passed.executed, 12);
    assert_eq!(passed.failed_seeds, 0);
    assert_eq!(passed.elapsed_ms, 120);
    assert_eq!(passed.lines, Vec::<String>::new());
    let mut observed = calls.into_inner().map_err(|err| err.to_string())?;
    observed.sort_unstable();
    assert_eq!(observed, (5000..5012).map(|seed| (seed, 8)).collect::<Vec<_>>());

    // Detects seed-specific error and panic inside the window, silent outside.
    let defect = |seed: u64, _: usize| match seed {
        5003 => Err("planted".to_owned()),
        5007 => std::panic::resume_unwind(Box::new("planted panic")),
        _ => Ok(()),
    };
    let inside = make_window(5000, 10, 8)?.run_seeds("planted", &clock, defect);
    assert_eq!(inside.executed, 10);
    assert_eq!(inside.failed_seeds, 2);
    assert_eq!(inside.elapsed_ms, 0);
    assert_eq!(inside.lines.len(), 2);
    assert!(
        inside.lines[0].starts_with("DST-FAILURE track=planted seed=5003 trials=8 repeats=true ")
    );
    assert!(inside.lines[0].contains("--start-seed 5003 --seeds 1 --trials 8"));
    assert!(inside.lines[0].contains("--filter 'test(=seed_window::planted)'"));
    assert!(inside.lines[0].ends_with("error=planted"));
    assert!(inside.lines[1].contains(" seed=5007 "));
    assert!(inside.lines[1].contains("panicked; the message is above"));

    let outside = make_window(5008, 10, 8)?.run_seeds("planted", &clock, defect);
    assert_eq!(outside, SeedWindowFailures { executed: 10, ..SeedWindowFailures::default() });

    // Transient non-repeating failure reports repeats=false.
    let attempt = AtomicU32::new(0);
    let flaky = make_window(7, 1, 1)?.run_seeds("flaky", &clock, |_, _| {
        if attempt.fetch_add(1, Ordering::Relaxed) == 0 { Err("once".to_owned()) } else { Ok(()) }
    });
    assert_eq!(flaky.failed_seeds, 1);
    assert!(flaky.lines[0].contains(" repeats=false "));

    // Failure report caps lines at MAX_REPORTED_DST_FAILURES while counting all failures.
    let capped = make_window(1, 20, 1)?.run_seeds("capped", &clock, |_, _| Err("boom".to_owned()));
    assert_eq!(capped.executed, 20);
    assert_eq!(capped.failed_seeds, 20);
    assert_eq!(capped.lines.len(), MAX_REPORTED_DST_FAILURES);
    Ok(())
}

fn standard_lookup(name: &str) -> Result<String, env::VarError> {
    match name {
        DST_START_SEED_ENV => Ok("100".to_owned()),
        DST_SEED_COUNT_ENV => Ok("3".to_owned()),
        DST_CONFLUENCE_TRIALS_ENV => Ok("4".to_owned()),
        _ => Err(env::VarError::NotPresent),
    }
}

#[test]
fn track_runner_writes_passed_and_failed_receipts() -> Result<(), String> {
    let dir = fresh_temp_dir("track")?;
    let clock = ManualClock::new();

    // Pass with receipt written including measured elapsed_ms and status=passed.
    run_seed_window_track_with_env(
        standard_lookup,
        Some(&dir),
        "demo",
        &clock,
        |_, _| {
            let _ = clock.advance(Duration::from_millis(15));
            Ok(())
        },
        |count| {
            assert_eq!(count, 3);
            Ok(())
        },
    )?;
    let receipt = fs::read_to_string(dir.join("demo.receipt")).map_err(|err| err.to_string())?;
    assert_eq!(receipt, "start_seed=100 seeds=3 trials=4 elapsed_ms=45 status=passed\n");

    // Pass without receipt dir.
    run_seed_window_track_with_env(
        standard_lookup,
        None,
        "demo",
        &clock,
        |_, _| Ok(()),
        |_| Ok(()),
    )?;

    // Seed failure returns formatted summary and writes a failed receipt after finishing the window.
    let seed_err = run_seed_window_track_with_env(
        standard_lookup,
        Some(&dir),
        "seed_fail",
        &clock,
        |seed, _| {
            let _ = clock.advance(Duration::from_millis(5));
            if seed == 101 { Err("broken".to_owned()) } else { Ok(()) }
        },
        |_| Ok(()),
    );
    assert!(seed_err.as_ref().is_err_and(|msg| {
        msg.contains("seed_fail: 1 of 3 seeds failed (3 ran)") && msg.contains("seed=101")
    }));
    let seed_fail_receipt =
        fs::read_to_string(dir.join("seed_fail.receipt")).map_err(|err| err.to_string())?;
    assert_eq!(seed_fail_receipt, "start_seed=100 seeds=3 trials=4 elapsed_ms=20 status=failed\n");

    // Seed failure without receipt dir skips writing a receipt.
    let seed_err_no_dir = run_seed_window_track_with_env(
        standard_lookup,
        None,
        "seed_fail_no_dir",
        &clock,
        |_, _| Err("broken".to_owned()),
        |_| Ok(()),
    );
    assert!(seed_err_no_dir.is_err());

    // Window check failure formats whole-window replay command and writes a failed receipt.
    let window_err = run_seed_window_track_with_env(
        standard_lookup,
        Some(&dir),
        "window_fail",
        &clock,
        |_, _| {
            let _ = clock.advance(Duration::from_millis(3));
            Ok(())
        },
        |_| Err("too few faults".to_owned()),
    );
    assert!(window_err.as_ref().is_err_and(|msg| {
        msg.contains("DST-FAILURE track=window_fail start_seed=100 seeds=3 trials=4")
            && msg.contains("--start-seed 100 --seeds 3 --trials 4")
            && msg.contains("error=too few faults")
    }));
    let window_fail_receipt =
        fs::read_to_string(dir.join("window_fail.receipt")).map_err(|err| err.to_string())?;
    assert_eq!(window_fail_receipt, "start_seed=100 seeds=3 trials=4 elapsed_ms=9 status=failed\n");

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn track_runner_surfaces_env_and_receipt_io_errors() -> Result<(), String> {
    let dir = fresh_temp_dir("track-errors")?;
    let clock = ManualClock::new();

    // Env parse failure stops before any seed runs and writes no receipt.
    let ran_any = AtomicBool::new(false);
    let bad_env = run_seed_window_track_with_env(
        |name| match name {
            DST_START_SEED_ENV => Ok("1".to_owned()),
            _ => Err(env::VarError::NotPresent),
        },
        Some(&dir),
        "bad_env",
        &clock,
        |_, _| {
            ran_any.store(true, Ordering::Relaxed);
            Ok(())
        },
        |_| Ok(()),
    );
    assert!(bad_env.is_err());
    assert!(!ran_any.load(Ordering::Relaxed));
    assert!(!dir.join("bad_env.receipt").exists());

    // Unwritable receipt directory returns an error on pass, seed failure, and window failure.
    let missing_dir = dir.join("missing");
    let io_err = run_seed_window_track_with_env(
        standard_lookup,
        Some(&missing_dir),
        "io_fail",
        &clock,
        |_, _| Ok(()),
        |_| Ok(()),
    );
    assert!(io_err.as_ref().is_err_and(|msg| msg.contains("io_fail: cannot write the receipt")));

    let seed_io_err = run_seed_window_track_with_env(
        standard_lookup,
        Some(&missing_dir),
        "seed_io_fail",
        &clock,
        |_, _| Err("broken".to_owned()),
        |_| Ok(()),
    );
    assert!(seed_io_err.as_ref().is_err_and(|msg| {
        msg.contains("seed_io_fail: 3 of 3 seeds failed")
            && msg.contains("seed_io_fail: cannot write the receipt")
    }));

    let window_io_err = run_seed_window_track_with_env(
        standard_lookup,
        Some(&missing_dir),
        "window_io_fail",
        &clock,
        |_, _| Ok(()),
        |_| Err("too few faults".to_owned()),
    );
    assert!(window_io_err.as_ref().is_err_and(|msg| {
        msg.contains("DST-FAILURE track=window_io_fail")
            && msg.contains("window_io_fail: cannot write the receipt")
    }));

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// A pipe can't be synced, so the result tells whether a real sync ran.
#[cfg(all(unix, feature = "file-store"))]
#[test]
fn seeds_run_without_real_disk_syncs_and_a_track_can_put_its_own_in_place() -> Result<(), String> {
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::rc::Rc;
    use symbiote_runtime::sync_probe::{sync_all, sync_data, with_sync};

    let (_reader, writer) = io::pipe().map_err(|err| err.to_string())?;
    let pipe = File::from(OwnedFd::from(writer));
    assert!(sync_all(&pipe).is_err(), "a real sync of a pipe fails");

    let failures =
        RequestedSeedWindow::DEFAULT.run_seeds("syncs", &ManualClock::new(), |_seed, _trials| {
            sync_all(&pipe).and_then(|()| sync_data(&pipe)).map_err(|err| err.to_string())?;
            let own = with_sync(Rc::new(|_| Err(io::Error::other("own"))), || sync_all(&pipe));
            if own.is_err_and(|err| err.to_string() == "own") {
                Ok(())
            } else {
                Err("the stand-in of the track did not run".to_owned())
            }
        });

    assert_eq!((failures.executed, failures.lines), (2, Vec::new()));
    assert!(sync_all(&pipe).is_err(), "the real sync is back after the window");
    Ok(())
}
