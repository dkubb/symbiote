//! Opt-in end-to-end planted-defect canary check for the DST hunter
//! (`cargo xtask dst-canary`).
//!
//! Builds a disposable Git worktree and temporary branch with a defect
//! reachable only at a chosen seed in Window 2 (`[w..2*w)`), runs `sym watch`
//! in continuous mode across Window 1 (`[0..w)`) and Window 2 (`[w..2*w)`),
//! and verifies every stage end to end:
//!
//! 1. Window 1 passes (defect not reachable outside the chosen seed).
//! 2. Window 2 fails and logs a `DstSeed` `ReproWitness` in `babl-f-signals.jsonl`
//!    with a persisted SHA-256 pass output artifact and exact replay command.
//! 3. Executing the logged replay command inside the disposable worktree
//!    reproduces the exact same `DST-FAILURE` (matching track, seed, and defect).
//! 4. `sym babl-f report --signal-log <path> --json` surfaces the recorded
//!    `DstSeed` finding in both `clusters` and `orthogonal_challenges`.
//! 5. Disposable worktree, scratch directory, and temporary Git branch are
//!    removed unconditionally on exit (including on failure).
//!
//! Covers at least one kernel (`kernel_commands`), file store (`durable_worlds`),
//! and application (`app_crash_and_resume`) track. Strictly opt-in and NEVER
//! wired into `cargo xtask ci`.

use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::domain::{
    CanaryPassBudgetSecs, CanaryWindowSize, DstCanarySelection, DstCanaryTarget, GateKind,
    MAX_CANARY_PASS_BUDGET_SECS, MAX_CANARY_WINDOW_SIZE, MIN_CANARY_PASS_BUDGET_SECS,
    MIN_CANARY_WINDOW_SIZE,
};
use crate::merge_pr::CommandOutput;
use crate::runner::NullStdinCommand;

/// Subdirectory under `<repo_root>/target/` isolating `sym` binary builds for
/// `dst-canary` from the main workspace Cargo build cache.
pub(crate) const ISOLATED_TARGET_SUBDIR: &str = "dst-canary";

/// Canonical requirement tag attached by `sym watch` to `DstSeed` witnesses.
const EXPECTED_WITNESS_SCENARIO: &str = "@SIM-30";

/// Prefix for temporary Git branches created for disposable canary worktrees.
const CANARY_BRANCH_PREFIX: &str = "canary-dst-";

const USAGE_HINT: &str = "usage: cargo xtask dst-canary [--target <all|kernel|file-store|app>] [--seeds-per-window <1..=16>] [--pass-budget-secs <30..=3600>] [--dry-run]";

static CANARY_RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Parsed CLI configuration for `cargo xtask dst-canary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DstCanaryConfig {
    pub(crate) selection: DstCanarySelection,
    pub(crate) window_size: CanaryWindowSize,
    pub(crate) pass_budget: CanaryPassBudgetSecs,
    pub(crate) dry_run: bool,
}

/// Static planted-defect target specification for one canary track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CanaryDefectSpec {
    pub(crate) target: DstCanaryTarget,
    pub(crate) track: &'static str,
    pub(crate) relative_path: &'static str,
    pub(crate) anchor: &'static str,
    pub(crate) defect_marker: &'static str,
}

/// Verified end-to-end outcome for one canary target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CanaryTargetOutcome {
    pub(crate) target: DstCanaryTarget,
    pub(crate) track: &'static str,
    pub(crate) target_seed: u64,
    pub(crate) commit_oid: String,
    pub(crate) replay_command: String,
    pub(crate) artifact_digest: String,
}

/// Testable command execution seam supporting explicit environment overrides.
pub(crate) trait CanaryCommandRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String>;
}

pub(crate) struct SystemCanaryRunner;

impl CanaryCommandRunner for SystemCanaryRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        let mut command = NullStdinCommand::new(program, GateKind::Dst)
            .args(args)
            .current_dir(cwd)
            .env_remove("CARGO_TARGET_DIR");
        for &(key, val) in envs {
            command = command.env(key, val);
        }
        let output = command.run_output(&format!("failed to spawn `{program}`"))?;
        Ok(CommandOutput {
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Entrypoint for `cargo xtask dst-canary`.
///
/// # Errors
///
/// Returns an error if CLI flags are invalid, the disposable worktree cannot
/// be prepared, `sym watch` fails to find the defect in Window 2, the logged
/// replay command fails to reproduce the failure, `sym babl-f report` omits
/// the finding, or output writing fails.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut runner = SystemCanaryRunner;
    let mut stdout = io::stdout();
    let scratch_parent = env::temp_dir();
    run_with_deps(repo_root, extra_args, &scratch_parent, &mut runner, &mut stdout)
}

/// Return the static planted-defect specification for `target`.
#[must_use]
pub(crate) const fn defect_spec(target: DstCanaryTarget) -> CanaryDefectSpec {
    match target {
        DstCanaryTarget::Kernel => CanaryDefectSpec {
            target,
            track: "kernel_commands",
            relative_path: "crates/symbiote-sim/tests/integration/sim_scenarios/kernel_fuzz.rs",
            anchor: "pub(crate) fn check_command_seed(seed: u64) -> Result<(), SimError> {",
            defect_marker: "canary_kernel_defect",
        },
        DstCanaryTarget::FileStore => CanaryDefectSpec {
            target,
            track: "durable_worlds",
            relative_path: "crates/symbiote-sim/tests/integration/sim_scenarios/durable_world.rs",
            anchor: "pub(crate) fn check_seed(seed: u64) -> Result<(), SimError> {",
            defect_marker: "canary_file_store_defect",
        },
        DstCanaryTarget::App => CanaryDefectSpec {
            target,
            track: "app_crash_and_resume",
            relative_path: "apps/symbiote/tests/integration/app_dst.rs",
            anchor: "run_track(\"app_crash_and_resume\", |seed, _| run_app_crash_and_resume_seed(seed));",
            defect_marker: "canary_app_defect",
        },
    }
}

/// Inject a seed-gated planted defect for `target` into `source` so that only
/// `target_seed` fails on the target track while all other seeds run cleanly.
///
/// # Errors
///
/// Returns an error if the expected source anchor does not appear exactly once.
pub(crate) fn inject_planted_defect(
    source: &str,
    target: DstCanaryTarget,
    target_seed: u64,
) -> Result<String, String> {
    let spec = defect_spec(target);
    let matches = source.matches(spec.anchor).count();
    if matches != 1 {
        return Err(format!(
            "expected anchor `{}` exactly once in `{}`, found {matches}",
            spec.anchor, spec.relative_path
        ));
    }
    let replacement = match target {
        DstCanaryTarget::Kernel | DstCanaryTarget::FileStore => format!(
            "{}\n    if seed == {target_seed} {{\n        return Err(SimError::Oracle(OracleError::StateMismatch {{\n            field: \"{}\",\n        }}));\n    }}",
            spec.anchor, spec.defect_marker,
        ),
        DstCanaryTarget::App => format!(
            "run_track(\"app_crash_and_resume\", |seed, _| {{\n            if seed == {target_seed} {{\n                return Err(\"{}\".to_owned());\n            }}\n            run_app_crash_and_resume_seed(seed)\n        }});",
            spec.defect_marker,
        ),
    };
    Ok(source.replacen(spec.anchor, &replacement, 1))
}

fn take_opt_value<'a>(
    flag: &str,
    arg: &'a str,
    iter: &mut std::slice::Iter<'a, String>,
) -> Result<Option<&'a str>, String> {
    if let Some(val) = arg.strip_prefix(flag).and_then(|rest| rest.strip_prefix('=')) {
        return Ok(Some(val));
    }
    if arg == flag {
        let next = iter
            .next()
            .ok_or_else(|| format!("option `{flag}` requires a value ({USAGE_HINT})"))?;
        return Ok(Some(next.as_str()));
    }
    Ok(None)
}

fn set_once<T>(slot: &mut Option<T>, flag: &str, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `{flag}` option ({USAGE_HINT})"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_selection(raw: &str) -> Result<DstCanarySelection, String> {
    DstCanarySelection::parse(raw.trim()).map_err(|_| {
        format!(
            "invalid `--target` value `{raw}`: expected one of `all`, `kernel`, `file-store`, or `app`"
        )
    })
}

fn parse_window_size(raw: &str) -> Result<CanaryWindowSize, String> {
    let parsed = raw.trim().parse::<u8>().map_err(|err| {
        format!(
            "invalid `--seeds-per-window` value `{raw}`: expected integer in {MIN_CANARY_WINDOW_SIZE}..={MAX_CANARY_WINDOW_SIZE} ({err})"
        )
    })?;
    CanaryWindowSize::from_u8(parsed).ok_or_else(|| {
        format!(
            "out-of-range `--seeds-per-window` value `{parsed}`: expected integer in {MIN_CANARY_WINDOW_SIZE}..={MAX_CANARY_WINDOW_SIZE}"
        )
    })
}

fn parse_pass_budget(raw: &str) -> Result<CanaryPassBudgetSecs, String> {
    let parsed = raw.trim().parse::<u16>().map_err(|err| {
        format!(
            "invalid `--pass-budget-secs` value `{raw}`: expected integer in {MIN_CANARY_PASS_BUDGET_SECS}..={MAX_CANARY_PASS_BUDGET_SECS} ({err})"
        )
    })?;
    CanaryPassBudgetSecs::from_u16(parsed).ok_or_else(|| {
        format!(
            "out-of-range `--pass-budget-secs` value `{parsed}`: expected integer in {MIN_CANARY_PASS_BUDGET_SECS}..={MAX_CANARY_PASS_BUDGET_SECS}"
        )
    })
}

/// Parse CLI flags for `cargo xtask dst-canary`.
pub(crate) fn parse_args(extra_args: &[String]) -> Result<DstCanaryConfig, String> {
    let mut selection: Option<DstCanarySelection> = None;
    let mut window_size: Option<CanaryWindowSize> = None;
    let mut pass_budget: Option<CanaryPassBudgetSecs> = None;
    let mut dry_run = false;

    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = take_opt_value("--target", arg, &mut iter)? {
            set_once(&mut selection, "--target", parse_selection(val)?)?;
        } else if let Some(val) = take_opt_value("--seeds-per-window", arg, &mut iter)? {
            set_once(&mut window_size, "--seeds-per-window", parse_window_size(val)?)?;
        } else if let Some(val) = take_opt_value("--pass-budget-secs", arg, &mut iter)? {
            set_once(&mut pass_budget, "--pass-budget-secs", parse_pass_budget(val)?)?;
        } else if arg == "--dry-run" {
            dry_run = true;
        } else {
            return Err(format!("unsupported dst-canary argument `{arg}` ({USAGE_HINT})"));
        }
    }

    Ok(DstCanaryConfig {
        selection: selection.unwrap_or(DstCanarySelection::All),
        window_size: window_size.unwrap_or_else(CanaryWindowSize::default_window),
        pass_budget: pass_budget.unwrap_or_else(CanaryPassBudgetSecs::default_budget),
        dry_run,
    })
}

fn check_seed_window_json(
    window: &Value,
    expected_start: u64,
    expected_count: u64,
    expected_next: u64,
) -> bool {
    (window["start_seed"].as_u64(), window["seed_count"].as_u64(), window["next_seed"].as_u64())
        == (Some(expected_start), Some(expected_count), Some(expected_next))
}

/// Verify that `sym watch --json` passed `static_verify`, passed Window 1
/// `[0..w)`, and failed Window 2 `[w..2*w)` in continuous mode.
pub(crate) fn verify_watch_report(
    json_str: &str,
    commit_oid: &str,
    window_size: CanaryWindowSize,
) -> Result<(), String> {
    let report: Value = serde_json::from_str(json_str)
        .map_err(|err| format!("failed to parse `sym watch --json` output: {err}"))?;
    if report["format_version"].as_u64() != Some(2) {
        return Err(format!("expected watch format_version 2, got {}", report["format_version"]));
    }
    if report["stop_reason"].as_str() != Some("max_cycles_reached") {
        return Err(format!(
            "expected watch stop_reason `max_cycles_reached`, got {}",
            report["stop_reason"]
        ));
    }
    if report["cycles_executed"].as_u64() != Some(2) {
        return Err(format!("expected 2 watch cycles, got {}", report["cycles_executed"]));
    }
    let passes = report["passes"]
        .as_array()
        .ok_or_else(|| "watch report missing `passes` array".to_owned())?;
    let count = u64::from(window_size.as_u8());
    let win2_start = window_size.second_window_start();
    let win2_next = window_size.second_window_next();

    let static_ok = passes.iter().any(|p| {
        (p["commit_oid"].as_str(), p["pass"].as_str(), p["outcome"].as_str())
            == (Some(commit_oid), Some("static_verify"), Some("passed"))
    });
    if !static_ok {
        return Err(
            "watch report missing passing `static_verify` pass for canary commit".to_owned()
        );
    }
    let win1_ok = passes.iter().any(|p| {
        (
            p["commit_oid"].as_str(),
            p["pass"].as_str(),
            p["outcome"].as_str(),
            check_seed_window_json(&p["seed_window"], 0, count, win2_start),
        ) == (Some(commit_oid), Some("dst_sweep"), Some("passed"), true)
    });
    if !win1_ok {
        return Err(format!(
            "watch report missing passing Window 1 [0..{win2_start}) `dst_sweep` pass"
        ));
    }
    let win2_failed = passes.iter().any(|p| {
        (
            p["commit_oid"].as_str(),
            p["pass"].as_str(),
            p["outcome"].as_str(),
            check_seed_window_json(&p["seed_window"], win2_start, count, win2_next),
        ) == (Some(commit_oid), Some("dst_sweep"), Some("oracle_failed"), true)
    });
    if !win2_failed {
        return Err(format!(
            "watch report missing failing Window 2 [{win2_start}..{win2_next}) `dst_sweep` pass"
        ));
    }
    Ok(())
}

/// Extract the quoted `replay="..."` command from a watch observation summary.
pub(crate) fn extract_logged_replay_command(summary: &str) -> Result<String, String> {
    let (_, after) = summary
        .split_once("replay=\"")
        .ok_or_else(|| format!("logged summary missing `replay=\"...\"`: {summary}"))?;
    let (replay, _) = after
        .split_once('"')
        .ok_or_else(|| format!("logged summary has unterminated `replay` quote: {summary}"))?;
    let trimmed = replay.trim();
    if trimmed.is_empty() {
        return Err("logged `replay` command is empty".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Verify the `babl-f-signals.jsonl` log recorded a `DstSeed` witness in
/// Window 2 with a persisted SHA-256 artifact and return `(replay_command, artifact_digest)`.
pub(crate) fn verify_signal_log_and_extract_replay(
    jsonl: &str,
    commit_oid: &str,
    spec: CanaryDefectSpec,
    window_size: CanaryWindowSize,
    signal_log_path: &Path,
) -> Result<(String, String), String> {
    let target_seed = window_size.target_seed();
    let count = u64::from(window_size.as_u8());
    let win2_start = window_size.second_window_start();
    let win2_next = window_size.second_window_next();

    for (idx, line) in jsonl.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("invalid signal log JSON at line {}: {err}", idx + 1))?;
        let witness = &rec["event"]["body"]["witness"];
        let header = (
            rec["format_version"].as_u64(),
            rec["event"]["commit_oid"].as_str(),
            rec["event"]["source"].as_str(),
            rec["event"]["status"].as_str(),
            witness["witness_kind"].as_str(),
            witness["seed"].as_u64(),
            witness["scenario"].as_str(),
        );
        let expected_header = (
            Some(2),
            Some(commit_oid),
            Some("dst_sweep"),
            Some("observed"),
            Some("dst_seed"),
            Some(target_seed),
            Some(EXPECTED_WITNESS_SCENARIO),
        );
        if header != expected_header {
            continue;
        }
        if !check_seed_window_json(&rec["seed_window"], win2_start, count, win2_next) {
            return Err(format!(
                "DstSeed witness at line {} had wrong seed_window: {}",
                idx + 1,
                rec["seed_window"]
            ));
        }
        let summary = rec["event"]["body"]["summary"]
            .as_str()
            .ok_or_else(|| format!("DstSeed witness at line {} missing summary", idx + 1))?;
        let expected_track = format!("track={}", spec.track);
        let expected_seed = format!("seed={target_seed}");
        let required_fragments =
            [expected_track.as_str(), expected_seed.as_str(), "repeats=true", spec.defect_marker];
        if !required_fragments.iter().all(|frag| summary.contains(frag)) {
            continue;
        }
        let digest = witness["artifact_digest"]
            .as_str()
            .ok_or_else(|| "DstSeed witness missing `artifact_digest`".to_owned())?;
        let hex = digest
            .strip_prefix("sha256:")
            .ok_or_else(|| format!("expected `sha256:` artifact_digest, got `{digest}`"))?;
        let artifact_dir = signal_log_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("artifacts");
        let artifact_path = artifact_dir.join(format!("sha256_{hex}"));
        if !artifact_path.is_file() {
            return Err(format!(
                "persisted watch pass output artifact missing at `{}`",
                artifact_path.display()
            ));
        }
        let replay = extract_logged_replay_command(summary)?;
        return Ok((replay, digest.to_owned()));
    }

    Err(format!(
        "signal log missing matching `DstSeed` witness for track `{}` at seed {target_seed} on commit `{commit_oid}`",
        spec.track
    ))
}

/// Parse a logged `cargo xtask dst ...` replay command into argv tokens
/// (excluding the leading `cargo`) without invoking a shell.
pub(crate) fn parse_replay_command_args(replay_cmd: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut token_active = false;

    for ch in replay_cmd.chars() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
        } else if ch == '\'' {
            in_single = true;
            token_active = true;
        } else if ch.is_ascii_whitespace() {
            if token_active {
                tokens.push(std::mem::take(&mut current));
                token_active = false;
            }
        } else {
            current.push(ch);
            token_active = true;
        }
    }
    if in_single {
        return Err(format!("unterminated single quote in replay command: `{replay_cmd}`"));
    }
    if token_active {
        tokens.push(current);
    }
    let Some((program, rest)) = tokens.split_first() else {
        return Err("logged replay command is empty".to_owned());
    };
    let head =
        (program.as_str(), rest.first().map(String::as_str), rest.get(1).map(String::as_str));
    if head != ("cargo", Some("xtask"), Some("dst")) {
        return Err(format!(
            "unexpected logged replay command prefix (expected `cargo xtask dst ...`): `{replay_cmd}`"
        ));
    }
    Ok(rest.to_vec())
}

/// Verify that running the logged replay command exited non-zero and emitted a
/// matching `DST-FAILURE` diagnostic line for `spec` and `target_seed`.
pub(crate) fn verify_replay_output(
    output: &CommandOutput,
    spec: CanaryDefectSpec,
    target_seed: u64,
) -> Result<(), String> {
    if output.success() {
        return Err(format!(
            "logged replay command unexpectedly succeeded for track `{}` seed {target_seed}",
            spec.track
        ));
    }
    let expected_prefix = format!("DST-FAILURE track={} seed={target_seed} ", spec.track);
    let matched = output.stdout.lines().chain(output.stderr.lines()).any(|line| {
        let trimmed = line.trim();
        (
            trimmed.starts_with(&expected_prefix),
            trimmed.contains("repeats=true"),
            trimmed.contains(spec.defect_marker),
        ) == (true, true, true)
    });
    if !matched {
        return Err(format!(
            "replay output did not reproduce `{expected_prefix}... repeats=true ... {}`",
            spec.defect_marker
        ));
    }
    Ok(())
}

/// Verify that `sym babl-f report --json` surfaces the recorded `DstSeed`
/// finding in both `clusters` and `orthogonal_challenges`.
pub(crate) fn verify_babl_f_report(
    json_str: &str,
    spec: CanaryDefectSpec,
    target_seed: u64,
) -> Result<(), String> {
    let report: Value = serde_json::from_str(json_str)
        .map_err(|err| format!("failed to parse `sym babl-f report --json`: {err}"))?;
    if report["format_version"].as_u64() != Some(1) {
        return Err(format!("expected babl-f format_version 1, got {}", report["format_version"]));
    }
    if report["subcommand"].as_str() != Some("report") {
        return Err(format!("expected babl-f subcommand `report`, got {}", report["subcommand"]));
    }
    let clusters = report["clusters"]
        .as_array()
        .ok_or_else(|| "babl-f report missing `clusters` array".to_owned())?;
    let expected_track = format!("track={}", spec.track);
    let summary_matches = |s: &str| {
        [expected_track.as_str(), spec.defect_marker].iter().all(|needle| s.contains(needle))
    };
    let in_clusters = clusters.iter().any(|cluster| {
        let w = &cluster["representative_witness"];
        (
            w["witness_kind"].as_str(),
            w["seed"].as_u64(),
            w["scenario"].as_str(),
            cluster["sample_summary"].as_str().is_some_and(summary_matches),
        ) == (Some("dst_seed"), Some(target_seed), Some(EXPECTED_WITNESS_SCENARIO), true)
    });
    if !in_clusters {
        return Err(format!(
            "babl-f report `clusters` missing DstSeed finding for track `{}` seed {target_seed}",
            spec.track
        ));
    }
    let challenges = report["orthogonal_challenges"]
        .as_array()
        .ok_or_else(|| "babl-f report missing `orthogonal_challenges` array".to_owned())?;
    let in_challenges = challenges.iter().any(|ch| {
        let w = &ch["witness"];
        (
            ch["kind"].as_str(),
            w["witness_kind"].as_str(),
            w["seed"].as_u64(),
            w["scenario"].as_str(),
            ch["summary"].as_str().is_some_and(summary_matches),
        ) == (
            Some("disconfirming_counterexample"),
            Some("dst_seed"),
            Some(target_seed),
            Some(EXPECTED_WITNESS_SCENARIO),
            true,
        )
    });
    if !in_challenges {
        return Err(format!(
            "babl-f report `orthogonal_challenges` missing DstSeed counterexample for track `{}` seed {target_seed}",
            spec.track
        ));
    }
    Ok(())
}

fn run_checked_cmd(
    runner: &mut dyn CanaryCommandRunner,
    program: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, &str)],
) -> Result<CommandOutput, String> {
    let output = runner.run(program, args, cwd, envs)?;
    if output.success() {
        Ok(output)
    } else {
        let detail = output.stderr.trim();
        let tail = if detail.is_empty() { output.stdout.trim() } else { detail };
        Err(format!("command `{program} {}` failed: {tail}", args.join(" ")))
    }
}

fn cleanup_canary_worktree(
    runner: &mut dyn CanaryCommandRunner,
    repo_root: &Path,
    worktree_dir: &Path,
    scratch_root: &Path,
    temp_branch: &str,
) {
    let wt_str = worktree_dir.to_string_lossy().into_owned();
    drop(runner.run("git", &["worktree", "remove", "--force", &wt_str], repo_root, &[]));
    drop(fs::remove_dir_all(scratch_root));
    drop(runner.run("git", &["branch", "-D", temp_branch], repo_root, &[]));
    drop(runner.run("git", &["worktree", "prune"], repo_root, &[]));
}

fn prepare_disposable_canary_commit(
    repo_root: &Path,
    scratch_root: &Path,
    worktree_dir: &Path,
    temp_branch: &str,
    spec: CanaryDefectSpec,
    target_seed: u64,
    runner: &mut dyn CanaryCommandRunner,
) -> Result<String, String> {
    fs::create_dir_all(scratch_root).map_err(|err| {
        format!("failed to create canary scratch dir `{}`: {err}", scratch_root.display())
    })?;

    let wt_str = worktree_dir.to_string_lossy().into_owned();
    drop(run_checked_cmd(
        runner,
        "git",
        &["worktree", "add", "-b", temp_branch, &wt_str, "HEAD"],
        repo_root,
        &[],
    )?);

    let target_file = worktree_dir.join(spec.relative_path);
    let original = fs::read_to_string(&target_file)
        .map_err(|err| format!("failed to read `{}`: {err}", target_file.display()))?;
    let mutated = inject_planted_defect(&original, spec.target, target_seed)?;
    fs::write(&target_file, mutated)
        .map_err(|err| format!("failed to write `{}`: {err}", target_file.display()))?;

    drop(run_checked_cmd(runner, "git", &["add", spec.relative_path], worktree_dir, &[])?);
    let commit_msg = format!(
        "Add disposable DST canary defect for {}\n\nTask: T-VERIFY-DST-HUNTER-CANARY",
        spec.target.as_str()
    );
    drop(run_checked_cmd(
        runner,
        "git",
        &[
            "-c",
            "user.name=Symbiote Canary",
            "-c",
            "user.email=canary@symbiote.invalid",
            "commit",
            "--no-verify",
            "-m",
            &commit_msg,
        ],
        worktree_dir,
        &[],
    )?);
    let rev = run_checked_cmd(runner, "git", &["rev-parse", "HEAD"], worktree_dir, &[])?;
    Ok(rev.stdout.trim().to_owned())
}

fn execute_single_canary(
    repo_root: &Path,
    sym_bin: &Path,
    scratch_root: &Path,
    temp_branch: &str,
    target: DstCanaryTarget,
    config: &DstCanaryConfig,
    runner: &mut dyn CanaryCommandRunner,
) -> Result<CanaryTargetOutcome, String> {
    let spec = defect_spec(target);
    let target_seed = config.window_size.target_seed();
    let worktree_dir = scratch_root.join("worktree");
    let watch_scratch = scratch_root.join("watch-scratch");
    let signal_log = scratch_root.join("babl-f-signals.jsonl");
    let commit_oid = prepare_disposable_canary_commit(
        repo_root,
        scratch_root,
        &worktree_dir,
        temp_branch,
        spec,
        target_seed,
        runner,
    )?;

    let wt_str = worktree_dir.to_string_lossy().into_owned();
    let sym_str = sym_bin.to_string_lossy().into_owned();
    let watch_scratch_str = watch_scratch.to_string_lossy().into_owned();
    let signal_log_str = signal_log.to_string_lossy().into_owned();
    let seeds_str = config.window_size.as_u8().to_string();
    let budget_str = config.pass_budget.as_u16().to_string();

    let watch_out = run_checked_cmd(
        runner,
        &sym_str,
        &[
            "watch",
            "--repo",
            &wt_str,
            "--ref",
            temp_branch,
            "--continuous",
            "--dst-seeds",
            &seeds_str,
            "--max-cycles",
            "2",
            "--poll-ms",
            "1",
            "--pass-budget-secs",
            &budget_str,
            "--scratch-dir",
            &watch_scratch_str,
            "--signal-log",
            &signal_log_str,
            "--json",
        ],
        repo_root,
        &[],
    )?;
    verify_watch_report(&watch_out.stdout, &commit_oid, config.window_size)?;

    let signal_log_text = fs::read_to_string(&signal_log)
        .map_err(|err| format!("failed to read `{}`: {err}", signal_log.display()))?;
    let (replay_command, artifact_digest) = verify_signal_log_and_extract_replay(
        &signal_log_text,
        &commit_oid,
        spec,
        config.window_size,
        &signal_log,
    )?;

    let replay_args = parse_replay_command_args(&replay_command)?;
    let replay_refs: Vec<&str> = replay_args.iter().map(String::as_str).collect();
    let replay_out = runner.run("cargo", &replay_refs, &worktree_dir, &[])?;
    verify_replay_output(&replay_out, spec, target_seed)?;

    let report_out = run_checked_cmd(
        runner,
        &sym_str,
        &["babl-f", "report", "--repo", &wt_str, "--signal-log", &signal_log_str, "--json"],
        repo_root,
        &[],
    )?;
    verify_babl_f_report(&report_out.stdout, spec, target_seed)?;

    Ok(CanaryTargetOutcome {
        target,
        track: spec.track,
        target_seed,
        commit_oid,
        replay_command,
        artifact_digest,
    })
}

fn run_single_canary(
    repo_root: &Path,
    sym_bin: &Path,
    scratch_parent: &Path,
    target: DstCanaryTarget,
    config: &DstCanaryConfig,
    runner: &mut dyn CanaryCommandRunner,
) -> Result<CanaryTargetOutcome, String> {
    let seq = CANARY_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let temp_branch = format!("{CANARY_BRANCH_PREFIX}{}-{pid}-{seq}", target.as_str());
    let scratch_root =
        scratch_parent.join(format!("symbiote-dst-canary-{}-{pid}-{seq}", target.as_str()));
    let worktree_dir = scratch_root.join("worktree");

    let result = execute_single_canary(
        repo_root,
        sym_bin,
        &scratch_root,
        &temp_branch,
        target,
        config,
        runner,
    );
    cleanup_canary_worktree(runner, repo_root, &worktree_dir, &scratch_root, &temp_branch);
    result
}

pub(crate) fn run_with_deps(
    repo_root: &Path,
    extra_args: &[String],
    scratch_parent: &Path,
    runner: &mut dyn CanaryCommandRunner,
    out: &mut dyn io::Write,
) -> Result<(), String> {
    let config = parse_args(extra_args)?;
    let targets = config.selection.targets();
    let win2_start = config.window_size.second_window_start();
    let win2_next = config.window_size.second_window_next();
    let target_seed = config.window_size.target_seed();
    let isolated_target = repo_root.join("target").join(ISOLATED_TARGET_SUBDIR);

    writeln!(
        out,
        "dst-canary: selection={}, window1=[0..{win2_start}), window2=[{win2_start}..{win2_next}), target_seed={target_seed}, pass_budget={}s",
        config.selection.as_str(),
        config.pass_budget.as_u16(),
    )
    .map_err(|err| format!("failed to write dst-canary header: {err}"))?;

    if config.dry_run {
        for &target in targets {
            let spec = defect_spec(target);
            writeln!(
                out,
                "dst-canary: dry-run target={} track={} file={} target_seed={target_seed}",
                target.as_str(),
                spec.track,
                spec.relative_path,
            )
            .map_err(|err| format!("failed to write dst-canary dry-run plan: {err}"))?;
        }
        return Ok(());
    }

    let isolated_str = isolated_target.to_string_lossy().into_owned();
    drop(run_checked_cmd(
        runner,
        "cargo",
        &["build", "-p", "symbiote", "--bin", "sym"],
        repo_root,
        &[("CARGO_TARGET_DIR", &isolated_str)],
    )?);
    let sym_bin = isolated_target.join("debug").join(format!("sym{}", env::consts::EXE_SUFFIX));

    for &target in targets {
        let outcome =
            run_single_canary(repo_root, &sym_bin, scratch_parent, target, &config, runner)?;
        writeln!(
            out,
            "dst-canary: PASSED target={} track={} seed={} commit={} artifact={} replay=\"{}\"",
            outcome.target.as_str(),
            outcome.track,
            outcome.target_seed,
            outcome.commit_oid,
            outcome.artifact_digest,
            outcome.replay_command,
        )
        .map_err(|err| format!("failed to write dst-canary outcome: {err}"))?;
    }

    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/dst_canary.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/dst_canary.rs"]
mod proptests;
