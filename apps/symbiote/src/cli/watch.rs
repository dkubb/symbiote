//! Command-line arguments, value parsers, and validator for `sym watch`.

use core::str::FromStr as _;

use clap::{ArgAction, Args};
use symbiote_babl_runner::{
    DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_MAX_PASSES, DEFAULT_WATCH_PASS_BUDGET_SECS,
    DEFAULT_WATCH_POLL_MS, DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO, GitRefName, OutputFormat,
    PollIntervalMs, SeedCount, SignalLogPath as WatchSignalLogPath, WatchCycleLimit,
    WatchExplorationMode, WatchMaxCycles, WatchMaxPasses, WatchOptions, WatchPassBudgetSecs,
    WatchProbeCadence, WatchRepoPath, WatchScratchDir, WatchWindowBudgetMs,
};

use super::run::{parse_poll_ms_clap, parse_seed_count_value};
use super::types::CliParseError;

#[derive(Args, Debug)]
pub(super) struct ClapWatchArgs {
    /// Local Git ref watched for new commits (default: main).
    #[arg(long = "ref", default_value = DEFAULT_WATCH_REF, value_parser = parse_git_ref_name_value)]
    pub(super) git_ref: GitRefName,
    /// Path to the watched local Git repository (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    pub(super) repo: WatchRepoPath,
    /// Optional scratch directory holding detached worktrees and isolated Cargo target dirs.
    #[arg(long = "scratch-dir", value_parser = parse_watch_scratch_dir_value)]
    pub(super) scratch_dir: Option<WatchScratchDir>,
    /// Optional path to the append-only babl-f JSONL signal log.
    #[arg(long = "signal-log", value_parser = parse_watch_signal_log_path_value)]
    pub(super) signal_log: Option<WatchSignalLogPath>,
    /// Sleep duration in milliseconds between idle ref polls (1..=60000).
    #[arg(long = "poll-ms", value_parser = parse_poll_ms_clap)]
    pub(super) poll_ms: Option<PollIntervalMs>,
    /// Wall-clock budget in seconds per verification pass (1..=3600).
    #[arg(long = "pass-budget-secs", value_parser = parse_watch_pass_budget_secs_clap)]
    pub(super) pass_budget_secs: Option<WatchPassBudgetSecs>,
    /// Bounded DST seed count passed to cargo xtask dst --profile bounded (1..=100000).
    #[arg(long = "dst-seeds", value_parser = parse_seed_count_value)]
    pub(super) dst_seeds: Option<SeedCount>,
    /// Initial verification pass budget per commit (1..=4: verify, dst, dst-cov, dst-mutants). Periodic probes can exceed this budget when --max-passes is at least 2 and a DST pass is scheduled, and each configured periodic cadence (--cov-probe-every or --mutants-probe-every) replaces its corresponding initial budget selection independently.
    #[arg(long = "max-passes", value_parser = parse_watch_max_passes_clap)]
    pub(super) max_passes: Option<WatchMaxPasses>,
    /// Enable continuous idle state-space exploration across non-overlapping seed windows.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) continuous: bool,
    /// Periodic dst-cov plateau probe cadence in DST seed windows (1..=10000), due when the scheduled window (`completed_windows.saturating_add(1)`) is divisible by the cadence. Replaces the initial budget selection for dst-cov independently of --mutants-probe-every, runs only in cycles that schedule a DST pass (skipped for --max-passes 1 or when seed windows are exhausted), and retries of a harness-failed or timed-out sweep can repeat due probes without advancing the cursor.
    #[arg(long = "cov-probe-every", value_parser = parse_watch_probe_cadence_clap)]
    pub(super) cov_probe_every: Option<WatchProbeCadence>,
    /// Periodic diff-scoped dst-mutants probe cadence in DST seed windows (1..=10000), due when the scheduled window (`completed_windows.saturating_add(1)`) is divisible by the cadence. Replaces the initial budget selection for dst-mutants independently of --cov-probe-every, runs only in cycles that schedule a DST pass (skipped for --max-passes 1 or when seed windows are exhausted), and retries of a harness-failed or timed-out sweep can repeat due probes without advancing the cursor.
    #[arg(long = "mutants-probe-every", value_parser = parse_watch_probe_cadence_clap)]
    pub(super) mutants_probe_every: Option<WatchProbeCadence>,
    /// Maximum total wall-clock budget in milliseconds per exploration cycle (1..=86400000).
    #[arg(long = "max-window-budget-ms", value_parser = parse_watch_window_budget_ms_clap)]
    pub(super) max_window_budget_ms: Option<WatchWindowBudgetMs>,
    /// Evaluate the current ref tip once and exit cleanly.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) once: bool,
    /// Maximum poll cycles to execute before exiting cleanly (1..=100000).
    #[arg(long = "max-cycles", value_parser = parse_watch_max_cycles_clap)]
    pub(super) max_cycles: Option<WatchMaxCycles>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

fn parse_git_ref_name_value(raw: &str) -> Result<GitRefName, String> {
    GitRefName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

pub(super) fn parse_watch_repo_path_value(raw: &str) -> Result<WatchRepoPath, String> {
    WatchRepoPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

pub(super) fn parse_watch_scratch_dir_value(raw: &str) -> Result<WatchScratchDir, String> {
    WatchScratchDir::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_watch_signal_log_path_value(raw: &str) -> Result<WatchSignalLogPath, String> {
    WatchSignalLogPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_watch_pass_budget_secs_clap(raw: &str) -> Result<WatchPassBudgetSecs, String> {
    WatchPassBudgetSecs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_max_passes_clap(raw: &str) -> Result<WatchMaxPasses, String> {
    WatchMaxPasses::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_max_cycles_clap(raw: &str) -> Result<WatchMaxCycles, String> {
    WatchMaxCycles::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_probe_cadence_clap(raw: &str) -> Result<WatchProbeCadence, String> {
    WatchProbeCadence::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_window_budget_ms_clap(raw: &str) -> Result<WatchWindowBudgetMs, String> {
    WatchWindowBudgetMs::from_str(raw).map_err(|err| err.to_string())
}

pub(super) fn build_watch_options(args: ClapWatchArgs) -> Result<WatchOptions, CliParseError> {
    if args.once && args.continuous {
        return Err(CliParseError::ConflictingFlags { first: "--once", second: "--continuous" });
    }
    let cycle_limit = match (args.once, args.max_cycles) {
        (true, Some(_)) => {
            return Err(CliParseError::ConflictingFlags {
                first: "--once",
                second: "--max-cycles",
            });
        }
        (true, None) => WatchCycleLimit::Once,
        (false, Some(limit)) => WatchCycleLimit::Bounded(limit),
        (false, None) => WatchCycleLimit::UntilInterrupted,
    };
    let exploration_mode = if args.continuous {
        WatchExplorationMode::Continuous
    } else {
        WatchExplorationMode::SinglePass
    };
    Ok(WatchOptions {
        git_ref: args.git_ref,
        repo_path: args.repo,
        scratch_dir: args.scratch_dir,
        signal_log_path: args.signal_log,
        poll_ms: args.poll_ms.unwrap_or(PollIntervalMs::const_new::<DEFAULT_WATCH_POLL_MS>()),
        pass_budget_secs: args
            .pass_budget_secs
            .unwrap_or(WatchPassBudgetSecs::const_new::<DEFAULT_WATCH_PASS_BUDGET_SECS>()),
        dst_seeds: args.dst_seeds.unwrap_or(SeedCount::const_new::<DEFAULT_WATCH_DST_SEEDS>()),
        max_passes: args
            .max_passes
            .unwrap_or(WatchMaxPasses::const_new::<DEFAULT_WATCH_MAX_PASSES>()),
        cycle_limit,
        exploration_mode,
        cov_probe_every: args.cov_probe_every,
        mutants_probe_every: args.mutants_probe_every,
        max_window_budget_ms: args.max_window_budget_ms,
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    })
}
