use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    DEFAULT_START_SEED, DST_TEST_PACKAGE, DstSweepConfig, ISOLATED_TARGET_SUBDIR,
    SEED_WINDOW_TRACKS, build_dst_command_spec, format_command_spec, parse_args, run,
    run_with_program,
};
use crate::domain::{DstConfluenceTrials, DstFilterExpr, DstSeedCount, DstSweepProfile};

fn s(raw: &str) -> String {
    raw.to_owned()
}

struct FailingWriter;

impl io::Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("simulated write failure"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailAfterFirstLine {
    saw_newline: bool,
}

impl io::Write for FailAfterFirstLine {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.saw_newline {
            return Err(io::Error::other("second-line failure"));
        }
        if buf.contains(&b'\n') {
            self.saw_newline = true;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, String> {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-xtask-dst-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

#[test]
fn parses_defaults_and_all_supported_flag_forms() -> Result<(), String> {
    let defaults = parse_args(&[])?;
    assert_eq!(
        defaults,
        DstSweepConfig {
            profile: DstSweepProfile::Deep,
            start_seed: DEFAULT_START_SEED,
            seeds: DstSweepProfile::Deep.default_seed_count(),
            trials: DstConfluenceTrials::default_trials(),
            filter: None,
            window_requested: false,
            dry_run: false,
        }
    );

    let space_args = parse_args(&[
        s("--profile"),
        s("bounded"),
        s("--start-seed"),
        s("42"),
        s("--seeds"),
        s("128"),
        s("--trials"),
        s("16"),
        s("--filter"),
        s("test(sim_23)"),
        s("--dry-run"),
    ])?;
    assert_eq!(
        space_args,
        DstSweepConfig {
            profile: DstSweepProfile::Bounded,
            start_seed: 42,
            seeds: DstSeedCount::from_u32(128).ok_or("128 valid")?,
            trials: DstConfluenceTrials::from_u8(16).ok_or("16 valid")?,
            filter: Some(DstFilterExpr::try_new(s("test(sim_23)")).map_err(|e| e.to_string())?),
            window_requested: true,
            dry_run: true,
        }
    );

    let eq_args = parse_args(&[
        s("--profile=full"),
        s("--start-seed=99"),
        s("--seeds=2048"),
        s("--trials=32"),
        s("--filter=test(tier0)"),
    ])?;
    assert_eq!(eq_args.profile, DstSweepProfile::Full);
    assert_eq!(eq_args.start_seed, 99);
    assert_eq!(eq_args.seeds.as_u32(), 2048);
    assert_eq!(eq_args.trials.as_u8(), 32);
    assert_eq!(eq_args.filter.as_ref().map(DstFilterExpr::as_str), Some("test(tier0)"));
    assert!(!eq_args.dry_run);
    Ok(())
}

#[test]
fn rejects_missing_duplicate_invalid_and_unsupported_arguments() {
    let error_cases: &[(&[&str], &str)] = &[
        (&["--profile"], "requires a value argument"),
        (&["--profile=bogus"], "invalid `--profile`"),
        (&["--profile=deep", "--profile=full"], "duplicate `--profile`"),
        (&["--start-seed"], "requires a value argument"),
        (&["--start-seed=abc"], "invalid `--start-seed`"),
        (&["--start-seed=1", "--start-seed=2"], "duplicate `--start-seed`"),
        (&["--seeds"], "requires a value argument"),
        (&["--seeds=abc"], "invalid `--seeds`"),
        (&["--seeds=0"], "out-of-range `--seeds`"),
        (&["--seeds=100001"], "out-of-range `--seeds`"),
        (&["--seeds=10", "--seeds=20"], "duplicate `--seeds`"),
        (&["--trials"], "requires a value argument"),
        (&["--trials=abc"], "invalid `--trials`"),
        (&["--trials=0"], "out-of-range `--trials`"),
        (&["--trials=65"], "out-of-range `--trials`"),
        (&["--trials=4", "--trials=8"], "duplicate `--trials`"),
        (&["--filter"], "requires a value argument"),
        (&["--filter="], "invalid `--filter`"),
        (&["--filter=--release"], "invalid `--filter`"),
        (&["--filter=a", "--filter=b"], "duplicate `--filter`"),
        (&["--profilex"], "unsupported dst argument"),
        (&["--unknown"], "unsupported dst argument"),
        (&["positional"], "unsupported dst argument"),
    ];

    for &(raw_args, expected_fragment) in error_cases {
        let owned: Vec<String> = raw_args.iter().map(|arg| (*arg).to_owned()).collect();
        let err = parse_args(&owned);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains(expected_fragment)),
            "expected `{expected_fragment}` for {raw_args:?}, got: {err:?}"
        );
    }
}

#[test]
fn builds_isolated_dst_verification_profile_command_spec() -> Result<(), String> {
    let isolated_dir = Path::new("/repo/target").join(ISOLATED_TARGET_SUBDIR);
    let receipts = Path::new("/repo/receipts");

    let bounded_cfg = parse_args(&[s("--profile=bounded")])?;
    let bounded_spec =
        build_dst_command_spec(OsStr::new("cargo"), &isolated_dir, receipts, &bounded_cfg, &[]);
    assert_eq!(
        bounded_spec.args,
        vec![
            OsString::from("nextest"),
            OsString::from("run"),
            OsString::from("-p"),
            OsString::from(DST_TEST_PACKAGE),
            OsString::from("--release"),
            OsString::from("--profile"),
            OsString::from("dst"),
        ]
    );
    assert!(
        bounded_spec.envs.contains(&(
            OsString::from("CARGO_TARGET_DIR"),
            isolated_dir.as_os_str().to_os_string(),
        ))
    );
    assert!(bounded_spec.envs.contains(&(
        OsString::from("CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS"),
        OsString::from("true"),
    )));
    assert!(bounded_spec.envs.contains(&(
        OsString::from("CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS"),
        OsString::from("true"),
    )));

    let deep_cfg = parse_args(&[s("--profile=deep"), s("--filter=test(sim_23)")])?;
    let deep_spec = build_dst_command_spec(
        OsStr::new("cargo"),
        &isolated_dir,
        receipts,
        &deep_cfg,
        &[(OsString::from("EXTRA_KEY"), OsString::from("extra_val"))],
    );
    assert!(deep_spec.args.contains(&OsString::from("--run-ignored")));
    assert!(deep_spec.args.contains(&OsString::from("all")));
    assert!(deep_spec.args.contains(&OsString::from("-E")));
    assert!(deep_spec.args.contains(&OsString::from("test(sim_23)")));
    assert!(deep_spec.envs.contains(&(OsString::from("EXTRA_KEY"), OsString::from("extra_val"))));

    let formatted = format_command_spec(&deep_spec);
    assert!(
        formatted.contains(
            "cargo nextest run -p symbiote-sim --release --profile dst --run-ignored all"
        )
    );
    Ok(())
}

#[test]
fn runs_dry_run_and_propagates_write_spawn_and_exit_errors() -> Result<(), String> {
    let temp = TempDir::new("exec")?;

    // Dry-run succeeds via public `run` entry point too without spawning cargo.
    run(&temp.path, &[s("--dry-run"), s("--profile=bounded")])?;

    let mut out = Vec::new();
    run_with_program(
        &temp.path,
        &[s("--dry-run"), s("--profile=deep")],
        OsStr::new("cargo"),
        &[],
        &mut out,
    )?;
    let rendered = String::from_utf8(out).map_err(|e| e.to_string())?;
    assert!(rendered.contains("dst: profile=deep"));
    assert!(rendered.contains("dst: dry-run command: cargo nextest run"));

    // Writer failures on header and dry-run plan line.
    let header_err = run_with_program(
        &temp.path,
        &[s("--dry-run")],
        OsStr::new("cargo"),
        &[],
        &mut FailingWriter,
    );
    assert!(header_err.as_ref().is_err_and(|m| m.contains("failed to write dst header")));
    let plan_err = run_with_program(
        &temp.path,
        &[s("--dry-run")],
        OsStr::new("cargo"),
        &[],
        &mut FailAfterFirstLine { saw_newline: false },
    );
    assert!(plan_err.as_ref().is_err_and(|m| m.contains("failed to write dst dry-run plan")));

    // Fake executable returning 0 and non-zero.
    let ok_sh = temp.path.join("fake-cargo-ok.sh");
    fs::write(&ok_sh, "#!/bin/sh\nexit 0\n").map_err(|e| e.to_string())?;
    let fail_sh = temp.path.join("fake-cargo-fail.sh");
    fs::write(&fail_sh, "#!/bin/sh\nexit 7\n").map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&ok_sh, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        fs::set_permissions(&fail_sh, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }

    let mut ok_out = Vec::new();
    let unproven = run_with_program(
        &temp.path,
        &[s("--profile=bounded")],
        ok_sh.as_os_str(),
        &[],
        &mut ok_out,
    );
    assert!(unproven.is_err_and(|m| m.contains("the tests passed, but these")));

    let mut fail_out = Vec::new();
    let exit_err = run_with_program(
        &temp.path,
        &[s("--profile=bounded")],
        fail_sh.as_os_str(),
        &[],
        &mut fail_out,
    );
    assert!(exit_err.as_ref().is_err_and(|m| m.contains("exited with")));

    let mut spawn_out = Vec::new();
    let spawn_err = run_with_program(
        &temp.path,
        &[s("--profile=bounded")],
        OsStr::new("/nonexistent/symbiote-missing-cargo"),
        &[],
        &mut spawn_out,
    );
    assert!(spawn_err.as_ref().is_err_and(|m| m.contains("failed to spawn")));

    assert_eq!(super::run(&temp.path, &[s("--dry-run")]), Ok(()));
    assert!(super::run(&temp.path, &[s("--unknown")]).is_err());
    Ok(())
}

/// Write a stand-in for Cargo. `sh nextest run ...` runs this file, which writes a
/// passing receipt for each track in `$RAN` and a failing receipt for each track in
/// `$FAILED`, with the window in `$WINDOW` and status suffix in `$STATUS` if set,
/// and exits with `$EXIT_CODE` (default `0`).
fn write_fake_nextest(dir: &Path) -> io::Result<()> {
    fs::write(
        dir.join("nextest"),
        r#"seeds="start_seed=$SYMBIOTE_DST_START_SEED seeds=$SYMBIOTE_DST_SEED_COUNT"
for track in $RAN; do
    echo "${WINDOW:-$seeds trials=$SYMBIOTE_DST_CONFLUENCE_TRIALS}${STATUS- status=passed}" \
        > "$SYMBIOTE_DST_RECEIPT_DIR/$track.receipt"
done
for track in $FAILED; do
    echo "${WINDOW:-$seeds trials=$SYMBIOTE_DST_CONFLUENCE_TRIALS} status=failed" \
        > "$SYMBIOTE_DST_RECEIPT_DIR/$track.receipt"
done
[ -z "$EXTRA_ENTRY" ] || mkdir "$SYMBIOTE_DST_RECEIPT_DIR/directory"
[ -z "$NO_DIR" ] || rm -r "$SYMBIOTE_DST_RECEIPT_DIR"
exit "${EXIT_CODE:-0}"
"#,
    )
}

fn run_fake_nextest(
    dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    out: &mut dyn io::Write,
) -> Result<(), String> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let envs: Vec<_> = envs.iter().map(|&(k, v)| (OsString::from(k), OsString::from(v))).collect();
    run_with_program(dir, &args, OsStr::new("sh"), &envs, out)
}

/// Command-line arguments, stand-in settings, and the expected text.
type ReceiptCase<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);

#[test]
fn a_run_passes_only_with_proof_of_the_requested_window() -> Result<(), String> {
    let temp = TempDir::new("receipts")?;
    write_fake_nextest(&temp.path).map_err(|e| e.to_string())?;
    let window = ["--start-seed=5000", "--seeds=25", "--trials=8"];
    let filtered = ["--start-seed=5000", "--seeds=25", "--trials=8", "--filter=test(x)"];

    let every = SEED_WINDOW_TRACKS.join(" ");
    let all_but_one = SEED_WINDOW_TRACKS[1..].join(" ");
    let passing: [ReceiptCase<'_>; 3] = [
        (
            &window,
            &[("RAN", &every)],
            "dst: all 32 seed-window tracks ran start_seed=5000 seeds=25 trials=8\n",
        ),
        (
            &filtered,
            &[("RAN", "power_loss env_policy")],
            "tracks ran start_seed=5000 seeds=25 trials=8: env_policy, power_loss\n",
        ),
        (&["--filter=test(x)"], &[("RAN", "")], "so no seed window ran\n"),
    ];
    for (args, envs, expected) in passing {
        let mut out = Vec::new();
        run_fake_nextest(&temp.path, args, envs, &mut out)?;
        let text = String::from_utf8(out).map_err(|e| e.to_string())?;
        assert!(text.ends_with(expected), "{args:?}: {text}");
    }

    let failing: [ReceiptCase<'_>; 12] = [
        (&window, &[("RAN", "")], "tracks did not run"),
        (&filtered, &[("RAN", "")], "tracks did not run"),
        (&["--trials=8", "--filter=test(x)"], &[("RAN", "")], "tracks did not run"),
        (&["--seeds=25", "--filter=test(x)"], &[("RAN", "")], "tracks did not run"),
        (&[], &[("RAN", "")], "tracks did not run"),
        (&window, &[("RAN", &all_but_one)], "seeds=25 trials=8: atlas_routing"),
        (
            &window,
            &[("RAN", &all_but_one), ("FAILED", "atlas_routing")],
            "recorded failure for start_seed=5000 seeds=25 trials=8: atlas_routing",
        ),
        (
            &window,
            &[("RAN", "env_policy"), ("WINDOW", "start_seed=1 seeds=25 trials=8")],
            "does not prove",
        ),
        (&window, &[("RAN", "env_policy"), ("STATUS", " status=unknown")], "does not prove"),
        (&window, &[("RAN", "unknown")], "does not prove"),
        (&window, &[("RAN", ""), ("EXTRA_ENTRY", "1")], "failed to read"),
        (&window, &[("RAN", ""), ("NO_DIR", "1")], "failed to read"),
    ];
    for (args, envs, expected) in failing {
        let result = run_fake_nextest(&temp.path, args, envs, &mut Vec::new());
        assert!(result.as_ref().is_err_and(|e| e.contains(expected)), "{envs:?}: {result:?}");
    }

    let ran_all = [("RAN", every.as_str())];
    let mut second_line_fails = FailAfterFirstLine { saw_newline: false };
    let unwritten = run_fake_nextest(&temp.path, &window, &ran_all, &mut second_line_fails);
    assert!(unwritten.is_err_and(|e| e.contains("failed to write dst summary")));
    let left_over: Vec<_> = fs::read_dir(temp.path.join("target").join(ISOLATED_TARGET_SUBDIR))
        .map_err(|e| e.to_string())?
        .collect();
    assert!(left_over.is_empty(), "receipts remain: {left_over:?}");

    // The receipt directory cannot be created below a file.
    let blocked = TempDir::new("receipts-blocked")?;
    fs::write(blocked.path.join("target"), "").map_err(|e| e.to_string())?;
    let blocked_run = run_fake_nextest(&blocked.path, &window, &ran_all, &mut Vec::new());
    assert!(blocked_run.is_err_and(|e| e.contains("failed to create")));
    Ok(())
}

#[test]
fn a_failed_run_still_audits_and_reports_seed_window_receipts() -> Result<(), String> {
    let temp = TempDir::new("failed-receipts")?;
    write_fake_nextest(&temp.path).map_err(|e| e.to_string())?;
    let window = ["--start-seed=5000", "--seeds=25", "--trials=8"];
    let every = SEED_WINDOW_TRACKS.join(" ");
    let all_but_one = SEED_WINDOW_TRACKS[1..].join(" ");

    let mut complete_fail_out = Vec::new();
    let complete_fail = run_fake_nextest(
        &temp.path,
        &window,
        &[("RAN", &all_but_one), ("FAILED", "atlas_routing"), ("EXIT_CODE", "1")],
        &mut complete_fail_out,
    );
    let complete_fail_stdout = String::from_utf8(complete_fail_out).map_err(|e| e.to_string())?;
    assert!(complete_fail.as_ref().is_err_and(|e| {
        e.contains("exited with")
            && e.contains(
                "all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: atlas_routing)",
            )
    }));
    assert!(complete_fail_stdout.ends_with(
        "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: atlas_routing)\n"
    ));

    let mut all_passed_fail_out = Vec::new();
    let all_passed_fail = run_fake_nextest(
        &temp.path,
        &window,
        &[("RAN", &every), ("EXIT_CODE", "1")],
        &mut all_passed_fail_out,
    );
    let all_passed_stdout = String::from_utf8(all_passed_fail_out).map_err(|e| e.to_string())?;
    assert!(all_passed_fail.as_ref().is_err_and(|e| {
        e.contains("all 32 seed-window tracks passed start_seed=5000 seeds=25 trials=8, but the test command failed")
    }));
    assert!(all_passed_stdout.ends_with(
        "dst: all 32 seed-window tracks passed start_seed=5000 seeds=25 trials=8, but the test command failed\n"
    ));

    let mut incomplete_fail_out = Vec::new();
    let incomplete_fail = run_fake_nextest(
        &temp.path,
        &window,
        &[("FAILED", "atlas_routing"), ("EXIT_CODE", "1")],
        &mut incomplete_fail_out,
    );
    let incomplete_stdout = String::from_utf8(incomplete_fail_out).map_err(|e| e.to_string())?;
    assert!(incomplete_fail.as_ref().is_err_and(|e| {
        e.contains("incomplete start_seed=5000 seeds=25 trials=8: 1/32 seed-window tracks finished")
    }));
    assert!(incomplete_stdout.contains(
        "dst: incomplete start_seed=5000 seeds=25 trials=8: 1/32 seed-window tracks finished"
    ));

    let fail_receipt_err = run_fake_nextest(
        &temp.path,
        &window,
        &[("NO_DIR", "1"), ("EXIT_CODE", "1")],
        &mut Vec::new(),
    );
    assert!(fail_receipt_err.as_ref().is_err_and(|e| e.contains("failed to read")));

    let mut fail_summary_on_err = FailAfterFirstLine { saw_newline: false };
    let fail_unwritten = run_fake_nextest(
        &temp.path,
        &window,
        &[("RAN", &all_but_one), ("FAILED", "atlas_routing"), ("EXIT_CODE", "1")],
        &mut fail_summary_on_err,
    );
    assert!(fail_unwritten.is_err_and(|e| e.contains("failed to write dst summary")));
    Ok(())
}

#[test]
fn dst_is_never_wired_into_xtask_ci() -> Result<(), String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let main_src = fs::read_to_string(manifest_dir.join("src/main.rs"))
        .map_err(|err| format!("failed to read xtask/src/main.rs: {err}"))?;
    let ci_arm_start = main_src
        .find("TaskCommand::Ci =>")
        .ok_or_else(|| "TaskCommand::Ci arm missing in xtask/src/main.rs".to_owned())?;
    let ci_arm_slice = &main_src[ci_arm_start..];
    let ci_arm_end = ci_arm_slice
        .find("\n    }\n")
        .ok_or_else(|| "failed to locate end of dispatch match in xtask/src/main.rs".to_owned())?;
    let ci_block = &ci_arm_slice[..ci_arm_end];
    assert!(
        !ci_block.contains("dst::run") && !ci_block.contains("dst_mutants::run"),
        "heavy opt-in DST commands must never be wired into `cargo xtask ci`: {ci_block}"
    );
    Ok(())
}
