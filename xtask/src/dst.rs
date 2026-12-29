//! Opt-in deep DST sweep runner (`cargo xtask dst`).
//!
//! Runs `symbiote-sim` and `symbiote` (`app_dst`) under an isolated release-like
//! verification profile (`target/dst-sweep`,
//! `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true`,
//! `CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true`) with Verus-bounded seed,
//! trial, profile, and filter controls so deeper simulation sweeps run at
//! optimized speed with all debug and overflow assertions active without
//! invalidating the main Cargo build cache.
//!
//! The seed-window tracks write one receipt each containing the proven window,
//! measured elapsed milliseconds, and whether the finished window passed or
//! failed. On pass, every required track must have a passing receipt and
//! per-track throughput is reported slowest first so slow tracks cannot starve
//! fast ones unnoticed; on failure, `cargo xtask dst` still audits and reports
//! the receipts so callers such as `sym watch` can distinguish a completed
//! oracle failure from a build error or partial run.
//!
//! This command is strictly opt-in / scheduled and is NEVER wired into
//! `cargo xtask ci`.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::{fs, io, process};

use crate::domain::{
    DstConfluenceTrials, DstFilterExpr, DstSeedCount, DstSweepProfile, DstTrackSelection, GateKind,
    MAX_DST_CONFLUENCE_TRIALS, MAX_DST_SEED_COUNT, MIN_DST_CONFLUENCE_TRIALS, MIN_DST_SEED_COUNT,
};
use crate::runner::NullStdinCommand;

/// Subdirectory under `<repo_root>/target/` isolating `dst` sweep artifacts
/// from the main workspace Cargo build cache.
pub(crate) const ISOLATED_TARGET_SUBDIR: &str = "dst-sweep";

/// Fixed Cargo package providing the core simulator DST oracle and chaos tracks.
pub(crate) const DST_TEST_PACKAGE: &str = "symbiote-sim";

/// Fixed Cargo package providing the in-process application DST tracks.
pub(crate) const DST_APP_PACKAGE: &str = "symbiote";

/// Fixed integration test target inside [`DST_TEST_PACKAGE`] providing core simulator DST tracks.
pub(crate) const SEED_WINDOW_TEST_TARGET: &str = "sim_scenarios";

/// Fixed integration test target inside [`DST_APP_PACKAGE`] providing app DST tracks.
pub(crate) const DST_APP_TEST_TARGET: &str = "app_dst";

/// `nextest` filter expression matching every top-level `seed_window::<track>` test
/// while excluding nested meta-tests under `seed_window::requested_window::*`.
pub(crate) const SEED_WINDOW_TRACKS_FILTER: &str = "test(/^seed_window::[^:]+$/)";

/// Seed-window tracks in `sim_scenarios/seed_window.rs` and `apps/symbiote/tests/integration/app_dst.rs`.
/// A run must have a receipt from each, so a track that is added or removed on one side only fails the run.
pub(crate) const SEED_WINDOW_TRACKS: &[&str] = &[
    "app_crash_and_resume",
    "app_long_history",
    "app_power_loss",
    "app_resume_settings",
    "app_signal_drain",
    "app_state_damage",
    "artifact_damage",
    "atlas_routing",
    "atlas_routing_contract",
    "atlas_worlds",
    "babl_commands",
    "backtest_loop",
    "cancel_wait",
    "cgroup_leaf",
    "cli_stop_contract",
    "clock_deadline",
    "continuous_sweep",
    "coordinator_misuse",
    "durable_artifact",
    "durable_worlds",
    "env_policy",
    "extra_args",
    "full_disk",
    "gemini_wire",
    "http_transport",
    "inactivity",
    "kernel_commands",
    "kernel_targeted_fuzz",
    "kernel_targeted_model",
    "log_creation",
    "mixed_reports",
    "multi_session",
    "noisy_reports",
    "ordered_reports",
    "plan_dag_context",
    "plan_gate_loop",
    "plan_grammar",
    "plan_text",
    "port_lifecycle",
    "power_loss",
    "preference_rulings",
    "process_control",
    "producer_descriptor",
    "provider_json",
    "real_children",
    "response_stream",
    "review_diff",
    "review_loop",
    "review_pack",
    "run_signals",
    "runner_contract",
    "setsid_containment",
    "shared_log",
    "signal_power",
    "sweep_output",
    "tier0_context",
    "tier0_event_log",
    "tier0_petri",
    "tier0_scheduler",
    "unconfirmed_stop",
    "watch_loop",
    "worker_log",
];

/// Default starting seed for `cargo xtask dst`.
pub(crate) const DEFAULT_START_SEED: u64 = 1;

enum TrackReceiptStatus {
    Passed,
    Failed,
}

struct ParsedTrackReceipt {
    elapsed_ms: u64,
    status: TrackReceiptStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DstSweepConfig {
    profile: DstSweepProfile,
    start_seed: u64,
    seeds: DstSeedCount,
    trials: DstConfluenceTrials,
    selection: DstTrackSelection,
    /// Whether the command line names a seed window (`--start-seed`, `--seeds`, or `--trials`).
    window_requested: bool,
    dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandSpec {
    program: OsString,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
}

/// Run `cargo xtask dst` against `repo_root`.
///
/// # Errors
///
/// Returns an error if CLI flags are invalid, header output cannot be written,
/// or the underlying `cargo nextest` invocation fails to spawn or exits non-zero.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut stdout = io::stdout();
    run_with_program(repo_root, extra_args, OsStr::new("cargo"), &[], &mut stdout)
}

fn run_with_program(
    repo_root: &Path,
    extra_args: &[String],
    cargo_program: &OsStr,
    extra_envs: &[(OsString, OsString)],
    out: &mut dyn io::Write,
) -> Result<(), String> {
    let config = parse_args(extra_args)?;
    let isolated_dir = repo_root.join("target").join(ISOLATED_TARGET_SUBDIR);
    let receipts = isolated_dir.join(format!("receipts-{}", process::id()));
    let spec = build_dst_command_spec(cargo_program, &isolated_dir, &receipts, &config, extra_envs);

    writeln!(
        out,
        "dst: profile={}, start_seed={}, seeds={}, trials={}, target_dir={}",
        config.profile.as_str(),
        config.start_seed,
        config.seeds.as_u32(),
        config.trials.as_u8(),
        isolated_dir.display(),
    )
    .map_err(|err| format!("failed to write dst header: {err}"))?;

    if config.dry_run {
        writeln!(out, "dst: dry-run command: {}", format_command_spec(&spec))
            .map_err(|err| format!("failed to write dst dry-run plan: {err}"))?;
        return Ok(());
    }

    // A leftover directory from a stopped run must not prove this one, so it has to be new.
    drop(fs::remove_dir_all(&receipts));
    fs::create_dir_all(&isolated_dir)
        .and_then(|()| fs::create_dir(&receipts))
        .map_err(|err| format!("failed to create `{}`: {err}", receipts.display()))?;
    let cmd_outcome = run_command_spec(repo_root, &spec);
    let receipt_outcome = check_receipts(&receipts, &config, cmd_outcome.is_ok());
    drop(fs::remove_dir_all(&receipts));
    match (cmd_outcome, receipt_outcome) {
        (Ok(()), Ok(summary)) => writeln!(out, "dst: {summary}")
            .map_err(|err| format!("failed to write dst summary: {err}")),
        (Ok(()), Err(err)) => Err(err),
        (Err(cmd_err), Ok(summary)) => {
            writeln!(out, "dst: {summary}")
                .map_err(|err| format!("failed to write dst summary: {err}"))?;
            Err(format!("{cmd_err} ({summary})"))
        }
        (Err(cmd_err), Err(receipt_err)) => Err(format!("{cmd_err} ({receipt_err})")),
    }
}

fn parse_receipt(receipt: &str, expected_window: &str) -> Option<ParsedTrackReceipt> {
    let rest = receipt.trim_end().strip_prefix(expected_window)?;
    let after_ms = rest.strip_prefix(" elapsed_ms=")?;
    let (raw_ms, raw_status) = after_ms.split_once(" status=")?;
    let elapsed_ms = raw_ms.parse::<u64>().ok()?;
    let status = match raw_status {
        "passed" => TrackReceiptStatus::Passed,
        "failed" => TrackReceiptStatus::Failed,
        _ => return None,
    };
    Some(ParsedTrackReceipt { elapsed_ms, status })
}

fn format_track_throughput(track: &str, seeds: u32, elapsed_ms: u64) -> String {
    let denom_ms = u128::from(elapsed_ms.max(1));
    let tenths = (u128::from(seeds) * 10_000) / denom_ms;
    let whole = tenths / 10;
    let frac = tenths % 10;
    let prefix = if elapsed_ms == 0 { ">=" } else { "" };
    format!("  {track}: {seeds} seeds in {elapsed_ms}ms ({prefix}{whole}.{frac} seeds/s)")
}

fn format_throughput_report(ran: &BTreeMap<&str, ParsedTrackReceipt>, seeds: u32) -> String {
    let mut rows: Vec<(&str, u64)> = ran.iter().map(|(&track, r)| (track, r.elapsed_ms)).collect();
    rows.sort_by_key(|&(track, ms)| (Reverse(ms), track));
    let mut lines = Vec::with_capacity(1 + rows.len());
    lines.push("dst: throughput (slowest first):".to_owned());
    for (track, elapsed_ms) in rows {
        lines.push(format_track_throughput(track, seeds, elapsed_ms));
    }
    lines.join("\n")
}

/// Check that the seed-window tracks ran the window in `config`, and describe
/// the proof alongside per-track throughput.
///
/// On a passing run without `--filter`, every track must have a passing receipt
/// (with `--filter`, at least one must have run if the command line names a window).
/// On a failing run, still inspects the receipts and reports whether every track
/// finished the requested window (with at least one recorded failure) or whether
/// the run was incomplete.
fn check_receipts(
    dir: &Path,
    config: &DstSweepConfig,
    tests_passed: bool,
) -> Result<String, String> {
    let entries = fs::read_dir(dir)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
    let window = format!(
        "start_seed={} seeds={} trials={}",
        config.start_seed,
        config.seeds.as_u32(),
        config.trials.as_u8()
    );
    let mut ran: BTreeMap<&str, ParsedTrackReceipt> = BTreeMap::new();
    for path in entries.iter().map(fs::DirEntry::path) {
        let receipt = fs::read_to_string(&path)
            .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
        let (track, parsed) = SEED_WINDOW_TRACKS
            .iter()
            .copied()
            .find(|track| path.file_name() == Some(OsStr::new(&format!("{track}.receipt"))))
            .and_then(|track| parse_receipt(&receipt, &window).map(|parsed| (track, parsed)))
            .ok_or_else(|| {
                format!("`{}` does not prove `{window}`: `{receipt}`", path.display())
            })?;
        let _ = ran.insert(track, parsed);
    }
    let failed: Vec<&str> = ran
        .iter()
        .filter_map(|(&track, parsed)| {
            matches!(parsed.status, TrackReceiptStatus::Failed).then_some(track)
        })
        .collect();
    let missing: Vec<&str> =
        SEED_WINDOW_TRACKS.iter().copied().filter(|track| !ran.contains_key(track)).collect();
    if tests_passed {
        if !failed.is_empty() {
            return Err(format!(
                "the tests passed, but these seed-window tracks recorded failure for {window}: {}",
                failed.join(", ")
            ));
        }
        if missing.is_empty() {
            let throughput = format_throughput_report(&ran, config.seeds.as_u32());
            return Ok(format!("all {} seed-window tracks ran {window}\n{throughput}", ran.len()));
        }
        if !config.selection.requires_all_seed_tracks() {
            if !ran.is_empty() {
                let names: Vec<&str> = ran.keys().copied().collect();
                let throughput = format_throughput_report(&ran, config.seeds.as_u32());
                return Ok(format!(
                    "only these seed-window tracks ran {window}: {}\n{throughput}",
                    names.join(", ")
                ));
            }
            if !config.window_requested {
                return Ok(
                    "the filter selected no seed-window track, so no seed window ran".to_owned()
                );
            }
        }
        return Err(format!(
            "the tests passed, but these seed-window tracks did not run {window}: {}",
            missing.join(", ")
        ));
    }
    if missing.is_empty() && !failed.is_empty() {
        return Ok(format!(
            "all {} seed-window tracks finished {window} (failed: {})",
            ran.len(),
            failed.join(", ")
        ));
    }
    if missing.is_empty() {
        return Ok(format!(
            "all {} seed-window tracks passed {window}, but the test command failed",
            ran.len()
        ));
    }
    Ok(format!(
        "incomplete {window}: {}/{} seed-window tracks finished (missing: {})",
        ran.len(),
        SEED_WINDOW_TRACKS.len(),
        missing.join(", ")
    ))
}

fn parse_profile(raw: &str) -> Result<DstSweepProfile, String> {
    DstSweepProfile::parse(raw.trim()).map_err(|_| {
        format!("invalid `--profile` value `{raw}`: expected one of `bounded`, `deep`, or `full`")
    })
}

fn parse_start_seed(raw: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|err| format!("invalid `--start-seed` value `{raw}`: expected u64 ({err})"))
}

fn parse_seeds(raw: &str) -> Result<DstSeedCount, String> {
    let parsed = raw.trim().parse::<u32>().map_err(|err| {
        format!(
            "invalid `--seeds` value `{raw}`: expected integer in {MIN_DST_SEED_COUNT}..={MAX_DST_SEED_COUNT} ({err})"
        )
    })?;
    DstSeedCount::from_u32(parsed).ok_or_else(|| {
        format!(
            "out-of-range `--seeds` value `{parsed}`: expected integer in {MIN_DST_SEED_COUNT}..={MAX_DST_SEED_COUNT}"
        )
    })
}

fn parse_trials(raw: &str) -> Result<DstConfluenceTrials, String> {
    let parsed = raw.trim().parse::<u8>().map_err(|err| {
        format!(
            "invalid `--trials` value `{raw}`: expected integer in {MIN_DST_CONFLUENCE_TRIALS}..={MAX_DST_CONFLUENCE_TRIALS} ({err})"
        )
    })?;
    DstConfluenceTrials::from_u8(parsed).ok_or_else(|| {
        format!(
            "out-of-range `--trials` value `{parsed}`: expected integer in {MIN_DST_CONFLUENCE_TRIALS}..={MAX_DST_CONFLUENCE_TRIALS}"
        )
    })
}

fn parse_filter(raw: &str) -> Result<DstFilterExpr, String> {
    DstFilterExpr::try_new(raw.to_owned())
        .map_err(|err| format!("invalid `--filter` expression `{raw}`: {err}"))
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
        let next =
            iter.next().ok_or_else(|| format!("option `{flag}` requires a value argument"))?;
        return Ok(Some(next.as_str()));
    }
    Ok(None)
}

fn set_once<T>(slot: &mut Option<T>, flag: &str, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `{flag}` option; specify `{flag}` at most once"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_args(extra_args: &[String]) -> Result<DstSweepConfig, String> {
    let mut profile: Option<DstSweepProfile> = None;
    let mut start_seed: Option<u64> = None;
    let mut seeds: Option<DstSeedCount> = None;
    let mut trials: Option<DstConfluenceTrials> = None;
    let mut filter: Option<DstFilterExpr> = None;
    let mut seed_tracks_only: Option<()> = None;
    let mut dry_run = false;

    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = take_opt_value("--profile", arg, &mut iter)? {
            set_once(&mut profile, "--profile", parse_profile(val)?)?;
        } else if let Some(val) = take_opt_value("--start-seed", arg, &mut iter)? {
            set_once(&mut start_seed, "--start-seed", parse_start_seed(val)?)?;
        } else if let Some(val) = take_opt_value("--seeds", arg, &mut iter)? {
            set_once(&mut seeds, "--seeds", parse_seeds(val)?)?;
        } else if let Some(val) = take_opt_value("--trials", arg, &mut iter)? {
            set_once(&mut trials, "--trials", parse_trials(val)?)?;
        } else if let Some(val) = take_opt_value("--filter", arg, &mut iter)? {
            set_once(&mut filter, "--filter", parse_filter(val)?)?;
        } else if arg == "--seed-tracks-only" {
            set_once(&mut seed_tracks_only, "--seed-tracks-only", ())?;
        } else if arg == "--dry-run" {
            dry_run = true;
        } else {
            return Err(format!(
                "unsupported dst argument `{arg}`; expected `[--profile <bounded|deep|full>] [--start-seed <U64>] [--seeds <COUNT>] [--trials <COUNT>] [--seed-tracks-only|--filter <EXPR>] [--dry-run]`"
            ));
        }
    }

    let selection = match (seed_tracks_only, filter) {
        (Some(()), Some(_)) => {
            return Err(
                "cannot combine `--seed-tracks-only` with `--filter`; use one or the other"
                    .to_owned(),
            );
        }
        (Some(()), None) => DstTrackSelection::SeedTracksOnly,
        (None, Some(expr)) => DstTrackSelection::Filtered(expr),
        (None, None) => DstTrackSelection::AllTests,
    };

    let resolved_profile = profile.unwrap_or(DstSweepProfile::Deep);
    let window_requested = start_seed.is_some() || seeds.is_some() || trials.is_some();
    Ok(DstSweepConfig {
        profile: resolved_profile,
        start_seed: start_seed.unwrap_or(DEFAULT_START_SEED),
        seeds: seeds.unwrap_or_else(|| resolved_profile.default_seed_count()),
        trials: trials.unwrap_or_else(DstConfluenceTrials::default_trials),
        selection,
        window_requested,
        dry_run,
    })
}

fn build_dst_command_spec(
    cargo_program: &OsStr,
    isolated_dir: &Path,
    receipts: &Path,
    config: &DstSweepConfig,
    extra_envs: &[(OsString, OsString)],
) -> CommandSpec {
    let base_filter = if config.selection.is_seed_tracks_only() {
        format!(
            "((package(={DST_TEST_PACKAGE}) & binary(={SEED_WINDOW_TEST_TARGET})) | (package(={DST_APP_PACKAGE}) & binary(={DST_APP_TEST_TARGET}))) & {SEED_WINDOW_TRACKS_FILTER}"
        )
    } else {
        format!(
            "package(={DST_TEST_PACKAGE}) | (package(={DST_APP_PACKAGE}) & binary(={DST_APP_TEST_TARGET}))"
        )
    };
    let effective_filter = match &config.selection {
        DstTrackSelection::AllTests | DstTrackSelection::SeedTracksOnly => base_filter,
        DstTrackSelection::Filtered(expr) => format!("({base_filter}) & ({})", expr.as_str()),
    };
    let mut args = vec![
        OsString::from("nextest"),
        OsString::from("run"),
        OsString::from("-p"),
        OsString::from(DST_TEST_PACKAGE),
        OsString::from("-p"),
        OsString::from(DST_APP_PACKAGE),
        OsString::from("--release"),
        OsString::from("--profile"),
        OsString::from("dst"),
        OsString::from("-E"),
        OsString::from(effective_filter),
    ];
    if config.profile.runs_ignored() {
        args.push(OsString::from("--run-ignored"));
        args.push(OsString::from("all"));
    }

    let mut envs = vec![
        (OsString::from("CARGO_TARGET_DIR"), isolated_dir.as_os_str().to_os_string()),
        (OsString::from("CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS"), OsString::from("true")),
        (OsString::from("CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS"), OsString::from("true")),
        (OsString::from("PROPTEST_DISABLE_FAILURE_PERSISTENCE"), OsString::from("1")),
        (OsString::from("SYMBIOTE_DST_RECEIPT_DIR"), receipts.as_os_str().to_os_string()),
        (OsString::from("SYMBIOTE_DST_START_SEED"), OsString::from(config.start_seed.to_string())),
        (
            OsString::from("SYMBIOTE_DST_SEED_COUNT"),
            OsString::from(config.seeds.as_u32().to_string()),
        ),
        (
            OsString::from("SYMBIOTE_DST_CONFLUENCE_TRIALS"),
            OsString::from(config.trials.as_u8().to_string()),
        ),
    ];
    envs.extend(extra_envs.iter().cloned());

    CommandSpec { program: cargo_program.to_os_string(), args, envs }
}

fn format_command_spec(spec: &CommandSpec) -> String {
    let mut parts = Vec::with_capacity(1 + spec.args.len());
    parts.push(spec.program.to_string_lossy().into_owned());
    for arg in &spec.args {
        parts.push(arg.to_string_lossy().into_owned());
    }
    parts.join(" ")
}

fn run_command_spec(repo_root: &Path, spec: &CommandSpec) -> Result<(), String> {
    let mut cmd =
        NullStdinCommand::new(&spec.program, GateKind::Dst).current_dir(repo_root).args(&spec.args);
    for (key, value) in &spec.envs {
        cmd = cmd.env(key, value);
    }
    let status = cmd.run_status(&format!("failed to spawn `{}`", format_command_spec(spec)))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("command `{}` exited with {status}", format_command_spec(spec)))
    }
}

#[cfg(test)]
#[path = "../tests/unit/dst.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/dst.rs"]
mod proptests;
