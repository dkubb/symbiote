//! Lockstep Gherkin scenario integration tests for `spec/features/watch.feature`
//! (`@WATCH-01`..`@WATCH-13`).

#![forbid(unsafe_code)]

use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use symbiote::{
    CliCommand, CliParseError, DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_MAX_PASSES,
    DEFAULT_WATCH_PASS_BUDGET_SECS, DEFAULT_WATCH_POLL_MS, DEFAULT_WATCH_REF, GitRefName,
    MAX_CONSECUTIVE_HARNESS_FAILURES, OutputFormat, PollIntervalMs, RunnerError, SeedCount,
    SeedWindow, SignalLogPath, WATCH_SCRATCH_ROOT_DIR_NAME, WATCH_TARGET_PREFIX,
    WATCH_WORKTREE_PREFIX, WatchCycleLimit, WatchExplorationMode, WatchLogFormatVersion,
    WatchMaxCycles, WatchMaxPasses, WatchOptions, WatchPassBudgetSecs, WatchPassKind,
    WatchPassOutcome, WatchPassRecord, WatchProbeCadence, WatchRepoPath, WatchReport,
    WatchScratchDir, WatchStopReason, WatchWindowBudgetMs, execute_command_with_ports,
    execute_watch_with_ports, format_watch_report, load_signal_log, parse_and_replay_signal_log,
    parse_cli_args, watch_artifacts_dir,
};
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner, SharedBuildCacheMode, StdProcessRunner,
};
use symbiote_babl::{ClaimStatus, FormatVersion, GitOid, ReproWitness, SignalBody, SignalSource};
use symbiote_event_log::EventId;
use symbiote_runtime::{
    ArtifactLookup, ArtifactStore, FileArtifactStore, ManualClock, ManualDrainWait,
    ManualTempIdPort, SystemClock,
};

const OID_S1: &str = "0123456789abcdef0123456789abcdef01234567";
const OID_S2: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn temp_test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("symbiote-watch-it-{name}-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

/// Hybrid runner that executes real `git` commands against a temporary repo
/// while stubbing `cargo` verification passes so tests prove real detached
/// worktree pinning, isolated `CARGO_TARGET_DIR`, and cleanup end-to-end.
struct RealGitStubCargoRunner {
    git_runner: StdProcessRunner<SystemClock>,
    cargo_outcomes: VecDeque<Result<ProcessOutput, ProcessError>>,
    cargo_specs: Vec<(CommandSpec, ChildEnvPolicy)>,
    clock: Arc<ManualClock>,
}

impl RealGitStubCargoRunner {
    fn new(clock: Arc<ManualClock>) -> Self {
        Self {
            git_runner: StdProcessRunner::with_clock(SystemClock::new()),
            cargo_outcomes: VecDeque::new(),
            cargo_specs: Vec::new(),
            clock,
        }
    }
}

impl ProcessRunner for RealGitStubCargoRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.git_runner.run(spec)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.git_runner.run_with_timeout(spec, timeout)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.cargo_specs.push((spec.clone(), env_policy.clone()));
        let _ = self.clock.advance_millis(40);
        match self.cargo_outcomes.pop_front() {
            Some(Ok(out)) => Ok(Some(out)),
            Some(Err(err)) => Err(ProcessFailure::from_error(err)),
            None => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", ""))),
        }
    }
}

fn init_local_git_repo(repo_dir: &Path) -> Option<GitOid> {
    let mut runner = StdProcessRunner::with_clock(SystemClock::new());
    let run_git = |r: &mut StdProcessRunner<SystemClock>, args: &[&str]| -> Option<ProcessOutput> {
        let mut full = vec!["-C".to_owned(), repo_dir.to_string_lossy().into_owned()];
        full.extend(args.iter().map(|s| (*s).to_owned()));
        let spec = CommandSpec {
            program: symbiote_adapter_cli::ProgramName::try_new("git".to_owned()).ok()?,
            args: symbiote_adapter_cli::CommandArgs::try_new(full).ok()?,
            stdin: symbiote_adapter_cli::CommandStdin::empty(),
            working_dir: None,
        };
        let out = r.run_with_timeout(&spec, CliTimeoutSecs::const_new::<30>()).ok()?;
        out.exit.is_success().then_some(out)
    };

    fs::create_dir_all(repo_dir).ok()?;
    drop(run_git(&mut runner, &["init", "-b", "main"])?);
    drop(run_git(&mut runner, &["config", "user.name", "Symbiote Test"])?);
    drop(run_git(&mut runner, &["config", "user.email", "test@example.com"])?);
    fs::write(repo_dir.join("README.md"), "hello\n").ok()?;
    drop(run_git(&mut runner, &["add", "README.md"])?);
    drop(run_git(&mut runner, &["commit", "-m", "Initial commit"])?);
    let rev = run_git(&mut runner, &["rev-parse", "main"])?;
    GitOid::try_new(rev.stdout).ok()
}

// @WATCH-01
#[test]
fn watch_01_cli_parsing_enforces_defaults_safe_refs_and_cycle_conflicts() {
    let checked = (|| -> Option<()> {
        let default_cmd = parse_cli_args(["watch"]).ok()?;
        let CliCommand::Watch(opts) = default_cmd else {
            return None;
        };
        assert_eq!(opts.git_ref.as_str(), DEFAULT_WATCH_REF);
        assert_eq!(opts.poll_ms.as_u16(), DEFAULT_WATCH_POLL_MS);
        assert_eq!(opts.pass_budget_secs.as_u16(), DEFAULT_WATCH_PASS_BUDGET_SECS);
        assert_eq!(opts.dst_seeds.as_u32(), DEFAULT_WATCH_DST_SEEDS);
        assert_eq!(opts.max_passes.as_u8(), DEFAULT_WATCH_MAX_PASSES);
        assert_eq!(opts.cycle_limit, WatchCycleLimit::UntilInterrupted);
        assert_eq!(opts.format, OutputFormat::Text);

        let custom = parse_cli_args([
            "watch",
            "--ref",
            "refs/heads/release",
            "--repo",
            "/tmp/repo",
            "--scratch-dir",
            "/tmp/scratch",
            "--signal-log",
            "/tmp/signals.jsonl",
            "--poll-ms",
            "500",
            "--pass-budget-secs",
            "120",
            "--dst-seeds",
            "10",
            "--max-passes",
            "1",
            "--once",
            "--json",
        ])
        .ok()?;
        let CliCommand::Watch(custom_opts) = custom else {
            return None;
        };
        assert_eq!(custom_opts.git_ref.as_str(), "refs/heads/release");
        assert_eq!(custom_opts.max_passes.as_u8(), 1);
        assert_eq!(custom_opts.cycle_limit, WatchCycleLimit::Once);
        assert_eq!(custom_opts.format, OutputFormat::Json);

        assert!(matches!(
            parse_cli_args(["watch", "--ref", "--option-injection"]),
            Err(CliParseError::MissingFlagValue("--ref") | CliParseError::InvalidFlagValue { .. })
        ));
        assert!(matches!(
            parse_cli_args(["watch", "--ref", "main..HEAD"]),
            Err(CliParseError::InvalidFlagValue { flag: "--ref", .. })
        ));
        assert_eq!(
            parse_cli_args(["watch", "--once", "--max-cycles", "2"]),
            Err(CliParseError::ConflictingFlags { first: "--once", second: "--max-cycles" })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-02
#[test]
fn watch_02_real_git_detached_worktree_isolates_target_dir_and_cleans_up() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch02");
        let repo_dir = root.join("repo");
        let scratch_dir = root.join("scratch");
        let tip_oid = init_local_git_repo(&repo_dir)?;

        // Seed a stale scratch worktree and stale target dir before startup.
        let stale_wt = scratch_dir.join(format!("{WATCH_WORKTREE_PREFIX}stale-0"));
        let stale_target = scratch_dir.join(format!("{WATCH_TARGET_PREFIX}stale-0"));
        fs::create_dir_all(&stale_wt).ok()?;
        fs::create_dir_all(&stale_target).ok()?;

        // Dirty file in active repo must never be touched by sym watch.
        let active_dirty = repo_dir.join("active-wip.txt");
        fs::write(&active_dirty, "foreground-work").ok()?;

        let opts = WatchOptions {
            git_ref: GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: WatchRepoPath::try_new(repo_dir.to_string_lossy().into_owned()).ok()?,
            scratch_dir: Some(
                WatchScratchDir::try_new(scratch_dir.to_string_lossy().into_owned()).ok()?,
            ),
            signal_log_path: None,
            poll_ms: PollIntervalMs::const_new::<50>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<60>(),
            dst_seeds: SeedCount::const_new::<5>(),
            max_passes: WatchMaxPasses::const_new::<2>(),
            cycle_limit: WatchCycleLimit::Once,
            exploration_mode: WatchExplorationMode::SinglePass,
            cov_probe_every: None,
            mutants_probe_every: None,
            max_window_budget_ms: None,
            format: OutputFormat::Json,
        };

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(101)?);
        let interrupt = AtomicBool::new(false);
        let mut runner = RealGitStubCargoRunner::new(Arc::clone(&clock));

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        assert_eq!(report.stop_reason, WatchStopReason::CompletedOnce);
        assert_eq!(report.cleaned_worktrees, 2);
        assert_eq!(report.last_completed_commit.as_ref(), Some(&tip_oid));
        assert_eq!(runner.cargo_specs.len(), 2);

        for (spec, env_policy) in &runner.cargo_specs {
            let wd = spec.working_dir.as_ref()?.as_str();
            assert!(wd.starts_with(scratch_dir.to_string_lossy().as_ref()));
            assert!(wd.contains(WATCH_WORKTREE_PREFIX));
            assert!(!wd.starts_with(repo_dir.to_string_lossy().as_ref()));

            let SharedBuildCacheMode::SharedTargetDir(ref target) = *env_policy.build_cache()
            else {
                return None;
            };
            assert!(target.as_str().starts_with(scratch_dir.to_string_lossy().as_ref()));
            assert!(target.as_str().contains(WATCH_TARGET_PREFIX));
            assert!(!Path::new(wd).exists());
            assert!(!Path::new(target.as_str()).exists());
        }

        // Stale dirs cleaned, active working tree untouched.
        assert!(!stale_wt.exists());
        assert!(!stale_target.exists());
        assert_eq!(fs::read_to_string(&active_dirty).ok().as_deref(), Some("foreground-work"));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-02
#[test]
fn watch_02_real_git_relative_scratch_dir_with_external_repo_unifies_paths_and_cleans_up() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch02-rel");
        let repo_dir = root.join("repo");
        let rel_scratch = format!("target/watch02-rel-scratch-{}", std::process::id());
        let abs_scratch = std::path::absolute(Path::new(&rel_scratch)).ok()?;
        drop(fs::remove_dir_all(&abs_scratch));
        let tip_oid = init_local_git_repo(&repo_dir)?;

        let stale_wt = abs_scratch.join(format!("{WATCH_WORKTREE_PREFIX}stale-rel"));
        let stale_target = abs_scratch.join(format!("{WATCH_TARGET_PREFIX}stale-rel"));
        fs::create_dir_all(&stale_wt).ok()?;
        fs::create_dir_all(&stale_target).ok()?;

        let opts = WatchOptions {
            git_ref: GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: WatchRepoPath::try_new(repo_dir.to_string_lossy().into_owned()).ok()?,
            scratch_dir: Some(WatchScratchDir::try_new(rel_scratch).ok()?),
            signal_log_path: None,
            poll_ms: PollIntervalMs::const_new::<50>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<60>(),
            dst_seeds: SeedCount::const_new::<5>(),
            max_passes: WatchMaxPasses::const_new::<1>(),
            cycle_limit: WatchCycleLimit::Once,
            exploration_mode: WatchExplorationMode::SinglePass,
            cov_probe_every: None,
            mutants_probe_every: None,
            max_window_budget_ms: None,
            format: OutputFormat::Json,
        };

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(102)?);
        let interrupt = AtomicBool::new(false);
        let mut runner = RealGitStubCargoRunner::new(Arc::clone(&clock));

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        assert_eq!(report.stop_reason, WatchStopReason::CompletedOnce);
        assert_eq!(report.cleaned_worktrees, 2);
        assert_eq!(report.last_completed_commit.as_ref(), Some(&tip_oid));
        assert_eq!(Path::new(report.scratch_dir.as_str()), abs_scratch.as_path());
        assert_eq!(runner.cargo_specs.len(), 1);

        let (spec, env_policy) = &runner.cargo_specs[0];
        let wd = spec.working_dir.as_ref()?.as_str();
        assert!(Path::new(wd).is_absolute());
        assert!(Path::new(wd).starts_with(&abs_scratch));
        assert!(!Path::new(wd).exists());
        let SharedBuildCacheMode::SharedTargetDir(ref target) = *env_policy.build_cache() else {
            return None;
        };
        assert!(Path::new(target.as_str()).is_absolute());
        assert!(Path::new(target.as_str()).starts_with(&abs_scratch));
        assert!(!Path::new(target.as_str()).exists());
        assert!(!stale_wt.exists());
        assert!(!stale_target.exists());
        assert!(!repo_dir.join("target").exists());

        drop(fs::remove_dir_all(&root));
        drop(fs::remove_dir_all(&abs_scratch));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-03
#[test]
fn watch_03_budgeted_passes_emit_format_version_1_observed_signals_admitted_by_signal_log() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch03");
        let repo_dir = root.join("repo");
        let scratch_dir = root.join("scratch");
        let tip_oid = init_local_git_repo(&repo_dir)?;

        let opts = WatchOptions {
            git_ref: GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: WatchRepoPath::try_new(repo_dir.to_string_lossy().into_owned()).ok()?,
            scratch_dir: Some(
                WatchScratchDir::try_new(scratch_dir.to_string_lossy().into_owned()).ok()?,
            ),
            signal_log_path: None,
            poll_ms: PollIntervalMs::const_new::<50>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<30>(),
            dst_seeds: SeedCount::const_new::<7>(),
            max_passes: WatchMaxPasses::const_new::<2>(),
            cycle_limit: WatchCycleLimit::Once,
            exploration_mode: WatchExplorationMode::SinglePass,
            cov_probe_every: None,
            mutants_probe_every: None,
            max_window_budget_ms: None,
            format: OutputFormat::Json,
        };

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(202)?);
        let interrupt = AtomicBool::new(false);
        let mut runner = RealGitStubCargoRunner::new(Arc::clone(&clock));
        runner.cargo_outcomes.push_back(Ok(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(1)),
            "",
            "verify check failed",
        )));
        runner
            .cargo_outcomes
            .push_back(Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<30>() }));

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        assert_eq!(report.signals_emitted, 2);
        assert_eq!(report.passes[0].outcome, WatchPassOutcome::HarnessFailed);
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::TimedOut);

        let (records, signal_log) =
            load_signal_log(Path::new(report.signal_log_path.as_str())).ok()?;
        assert_eq!(records.len(), 2);
        assert_eq!(signal_log.len(), 2);
        for rec in &records {
            assert_eq!(rec.format_version, WatchLogFormatVersion::CURRENT);
            assert_eq!(rec.event.format_version(), FormatVersion::V1);
            assert_eq!(rec.event.status(), ClaimStatus::Observed);
            assert_eq!(rec.event.commit_oid(), &tip_oid);
        }
        assert_eq!(records[1].event.causal_parents().as_slice(), &[records[0].event_id]);
        assert_eq!(signal_log.causal_depth(records[0].event_id).map(|d| *d.as_inner()), Some(0));
        assert_eq!(signal_log.causal_depth(records[1].event_id).map(|d| *d.as_inner()), Some(1));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct PreemptRunner {
    queue: VecDeque<ProcessOutput>,
    clock: Arc<ManualClock>,
}

impl ProcessRunner for PreemptRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let out = self
            .queue
            .pop_front()
            .unwrap_or_else(|| ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
        if spec.program.as_str() == "git"
            && spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str)
                == Some("worktree")
            && spec.args.as_slice().get(3).map(symbiote_adapter_cli::CommandArg::as_str)
                == Some("add")
            && let Some(wt_path) = spec.args.as_slice().get(5)
        {
            drop(fs::create_dir_all(wt_path));
        }
        Ok(out)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let _ = self.clock.advance_millis(30);
        self.run(spec).map(Some).map_err(ProcessFailure::from_error)
    }
}

// @WATCH-04
#[test]
fn watch_04_mid_cycle_preemption_checkpoints_prior_signal_and_evaluates_newer_commit() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch04");
        let scratch = root.join("scratch");
        let opts = WatchOptions {
            git_ref: GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: WatchRepoPath::try_new(root.to_string_lossy().into_owned()).ok()?,
            scratch_dir: Some(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?,
            ),
            signal_log_path: None,
            poll_ms: PollIntervalMs::const_new::<25>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<60>(),
            dst_seeds: SeedCount::const_new::<10>(),
            max_passes: WatchMaxPasses::const_new::<2>(),
            cycle_limit: WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<2>()),
            exploration_mode: WatchExplorationMode::SinglePass,
            cov_probe_every: None,
            mutants_probe_every: None,
            max_window_budget_ms: None,
            format: OutputFormat::Json,
        };

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(303)?);
        let interrupt = AtomicBool::new(false);

        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");
        let mut runner = PreemptRunner {
            clock: Arc::clone(&clock),
            queue: VecDeque::from([
                // Common Git directory discovery
                ok(".git\n"),
                // Cycle 1: S1 pinned, pass 1 succeeds, rev-parse before pass 2 returns S2 -> PREEMPT!
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify s1 ok"),
                ok(&format!("{OID_S2}\n")),
                ok(""),
                ok(""),
                // Cycle 2: S2 pinned, pass 1 succeeds, rev-parse returns S2, pass 2 succeeds, cleanup
                ok(""),
                ok("verify s2 ok"),
                ok(&format!("{OID_S2}\n")),
                ok("dst s2 ok"),
                ok(""),
                ok(""),
            ]),
        };

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        assert_eq!(report.stop_reason, WatchStopReason::MaxCyclesReached);
        assert_eq!(report.preemptions, 1);
        assert_eq!(report.commits_evaluated, 2);
        assert_eq!(report.cleaned_worktrees, 2);
        assert_eq!(report.signals_emitted, 3);
        assert_eq!(report.last_completed_commit.as_ref().map(GitOid::as_str), Some(OID_S2));
        assert_eq!(report.passes.len(), 4);
        assert_eq!(report.passes[0].commit_oid.as_str(), OID_S1);
        assert_eq!(report.passes[0].outcome, WatchPassOutcome::Passed);
        assert_eq!(report.passes[1].commit_oid.as_str(), OID_S1);
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::Preempted);
        assert_eq!(report.passes[2].commit_oid.as_str(), OID_S2);
        assert_eq!(report.passes[2].outcome, WatchPassOutcome::Passed);
        assert_eq!(report.passes[3].commit_oid.as_str(), OID_S2);
        assert_eq!(report.passes[3].outcome, WatchPassOutcome::Passed);

        let (records, log) = load_signal_log(Path::new(report.signal_log_path.as_str())).ok()?;
        assert_eq!(records.len(), 3);
        assert_eq!(log.len(), 3);
        assert_eq!(records[0].event.commit_oid().as_str(), OID_S1);
        assert_eq!(records[1].event.commit_oid().as_str(), OID_S2);
        assert_eq!(records[2].event.commit_oid().as_str(), OID_S2);

        // Scratch directory has zero leftover worktree or target directories.
        for entry in fs::read_dir(&scratch).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(WATCH_WORKTREE_PREFIX));
            assert!(!name.starts_with(WATCH_TARGET_PREFIX));
        }

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_watch_05_cli_json_wiring() -> Option<()> {
    let root = temp_test_dir("watch05-cli");
    let scratch = root.join("scratch");
    let scratch_str = scratch.to_string_lossy().into_owned();
    let cli_cmd = parse_cli_args([
        "watch",
        "--scratch-dir",
        &scratch_str,
        "--max-passes",
        "1",
        "--once",
        "--json",
    ])
    .ok()?;
    let clock = Arc::new(ManualClock::new());
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(505)?);
    let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");
    let runner = PreemptRunner {
        clock: Arc::clone(&clock),
        queue: VecDeque::from([
            ok(&format!("{}\n", root.join("common-git").to_string_lossy())),
            ok(&format!("{OID_S1}\n")),
            ok(""),
            ok("verify ok"),
            ok(""),
            ok(""),
        ]),
    };
    let cli_json =
        execute_command_with_ports(&cli_cmd, runner, |_| None, &clock, &temp_id, &drain).ok()?;
    let parsed_cli: Value = serde_json::from_str(&cli_json).ok()?;
    assert_eq!(parsed_cli["format_version"].as_u64(), Some(2));
    assert_eq!(parsed_cli["stop_reason"].as_str(), Some("completed_once"));
    drop(fs::remove_dir_all(&root));
    Some(())
}

// @WATCH-05
#[test]
fn watch_05_golden_v2_and_legacy_v1_signal_log_match_and_fail_closed_on_tampering() {
    let checked = (|| -> Option<()> {
        let oid = GitOid::try_new(OID_S1).ok()?;
        let report = WatchReport {
            git_ref: GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: WatchRepoPath::try_new(".".to_owned()).ok()?,
            scratch_dir: WatchScratchDir::try_new("/tmp/symbiote-watch-golden".to_owned()).ok()?,
            signal_log_path: SignalLogPath::try_new(
                "/tmp/symbiote-watch-golden/babl-f-signals.jsonl".to_owned(),
            )
            .ok()?,
            stop_reason: WatchStopReason::CompletedOnce,
            cycles_executed: 1,
            commits_evaluated: 1,
            preemptions: 0,
            signals_emitted: 2,
            cleaned_worktrees: 1,
            last_completed_commit: Some(oid.clone()),
            passes: vec![
                WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: WatchPassKind::StaticVerify,
                    outcome: WatchPassOutcome::Passed,
                    elapsed_ms: 120,
                    event_id: Some(EventId::try_new(7, 1).ok()?),
                    seed_window: None,
                },
                WatchPassRecord {
                    commit_oid: oid,
                    pass: WatchPassKind::DstSweep,
                    outcome: WatchPassOutcome::Passed,
                    elapsed_ms: 340,
                    event_id: Some(EventId::try_new(7, 2).ok()?),
                    seed_window: None,
                },
            ],
            exploration: None,
        };

        let rendered: Value =
            serde_json::from_str(&format_watch_report(&report, OutputFormat::Json)).ok()?;
        let golden: Value =
            serde_json::from_str(include_str!("../fixtures/watch_output_v2.json")).ok()?;
        assert_eq!(rendered, golden);
        assert_eq!(
            rendered["format_version"].as_u64(),
            Some(u64::from(WatchLogFormatVersion::CURRENT.as_u8()))
        );

        let golden_v2_jsonl = include_str!("../fixtures/watch_signal_log_v2.jsonl");
        let (records_v2, log_v2) = parse_and_replay_signal_log(golden_v2_jsonl).ok()?;
        assert_eq!((records_v2.len(), log_v2.len()), (2, 2));
        assert!(records_v2.iter().all(|rec| rec.format_version == WatchLogFormatVersion::CURRENT));

        let golden_v1_jsonl = include_str!("../fixtures/watch_signal_log_v1.jsonl");
        let (records_v1, log_v1) = parse_and_replay_signal_log(golden_v1_jsonl).ok()?;
        assert_eq!((records_v1.len(), log_v1.len()), (2, 2));
        assert!(records_v1.iter().all(|rec| rec.format_version == WatchLogFormatVersion::V1));

        let bad_v0 = golden_v2_jsonl.replacen("\"format_version\":2", "\"format_version\":0", 1);
        assert!(parse_and_replay_signal_log(&bad_v0).is_err());
        let bad_v3 = golden_v2_jsonl.replacen("\"format_version\":2", "\"format_version\":3", 1);
        assert!(parse_and_replay_signal_log(&bad_v3).is_err());

        let cont_v1 = include_str!("../fixtures/watch_continuous_signal_log_v1.jsonl");
        let cont_v2 = include_str!("../fixtures/watch_continuous_signal_log_v2.jsonl");
        assert!(
            parse_and_replay_signal_log(&cont_v1.replacen(
                "\"format_version\":1,\"seed_window\"",
                "\"format_version\":2,\"seed_window\"",
                1,
            ))
            .is_err()
        );
        assert!(
            parse_and_replay_signal_log(&cont_v2.replacen(
                "\"format_version\":2,\"seed_window\"",
                "\"format_version\":1,\"seed_window\"",
                1,
            ))
            .is_err()
        );

        assert_watch_05_cli_json_wiring()?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct RecordingPreemptRunner {
    queue: VecDeque<ProcessOutput>,
    cargo_specs: Vec<(CommandSpec, Option<u64>)>,
    clock: Arc<ManualClock>,
    advance_ms: u64,
}

impl RecordingPreemptRunner {
    fn new(clock: Arc<ManualClock>, advance_ms: u64, outputs: Vec<ProcessOutput>) -> Self {
        Self { queue: VecDeque::from(outputs), cargo_specs: Vec::new(), clock, advance_ms }
    }
}

impl ProcessRunner for RecordingPreemptRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let out = self
            .queue
            .pop_front()
            .unwrap_or_else(|| ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
        if spec.program.as_str() == "git"
            && spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str)
                == Some("worktree")
            && spec.args.as_slice().get(3).map(symbiote_adapter_cli::CommandArg::as_str)
                == Some("add")
            && let Some(wt_path) = spec.args.as_slice().get(5)
        {
            drop(fs::create_dir_all(wt_path));
        }
        Ok(out)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.cargo_specs.push((spec.clone(), budget_ms));
        let _ = self.clock.advance_millis(self.advance_ms);
        self.run(spec).map(Some).map_err(ProcessFailure::from_error)
    }
}

fn make_continuous_options(
    root: &Path,
    scratch: &Path,
    log_file: &Path,
    max_cycles: WatchMaxCycles,
    cov_probe_every: Option<WatchProbeCadence>,
    mutants_probe_every: Option<WatchProbeCadence>,
    max_window_budget_ms: Option<WatchWindowBudgetMs>,
) -> Option<WatchOptions> {
    Some(WatchOptions {
        git_ref: GitRefName::try_new("main".to_owned()).ok()?,
        repo_path: WatchRepoPath::try_new(root.to_string_lossy().into_owned()).ok()?,
        scratch_dir: Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
        signal_log_path: Some(
            SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?,
        ),
        poll_ms: PollIntervalMs::const_new::<10>(),
        pass_budget_secs: WatchPassBudgetSecs::const_new::<60>(),
        dst_seeds: SeedCount::const_new::<10>(),
        max_passes: WatchMaxPasses::const_new::<2>(),
        cycle_limit: WatchCycleLimit::Bounded(max_cycles),
        exploration_mode: WatchExplorationMode::Continuous,
        cov_probe_every,
        mutants_probe_every,
        max_window_budget_ms,
        format: OutputFormat::Json,
    })
}

fn has_arg(spec: &CommandSpec, needle: &str) -> bool {
    spec.args.as_slice().iter().any(|arg| arg == needle)
}

fn assert_watch_06_restarted_process(
    opts: &WatchOptions,
    clock: &Arc<ManualClock>,
    temp_id: &ManualTempIdPort,
    drain: &ManualDrainWait,
    interrupt: &AtomicBool,
) -> Option<()> {
    let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");
    let mut runner2 = RecordingPreemptRunner::new(
        Arc::clone(clock),
        20,
        vec![
            ok(&format!("{OID_S1}\n")),
            ok(""),
            ok("dst 20..30 ok"),
            ok(&format!("{OID_S2}\n")),
            ok(""),
            ok(""),
            ok(""),
            ok("verify s2 ok"),
            ok(&format!("{OID_S2}\n")),
            ok("dst s2 0..10 ok"),
            ok(""),
            ok(""),
        ],
    );
    let rep2 =
        execute_watch_with_ports(opts, &mut runner2, clock, temp_id, drain, interrupt).ok()?;
    assert_eq!((rep2.cleaned_worktrees, rep2.passes.len()), (2, 3));
    assert_eq!(
        (rep2.passes[0].pass, rep2.passes[0].commit_oid.as_str()),
        (WatchPassKind::DstSweep, OID_S1)
    );
    assert_eq!(
        (rep2.passes[0].seed_window?.start_seed(), rep2.passes[0].seed_window?.next_seed()),
        (20, 30)
    );
    assert!(has_arg(&runner2.cargo_specs[0].0, "--seed-tracks-only"));
    assert_eq!(
        (rep2.passes[1].pass, rep2.passes[1].commit_oid.as_str()),
        (WatchPassKind::StaticVerify, OID_S2)
    );
    assert_eq!(
        (rep2.passes[2].pass, rep2.passes[2].commit_oid.as_str()),
        (WatchPassKind::DstSweep, OID_S2)
    );
    assert_eq!(
        (rep2.passes[2].seed_window?.start_seed(), rep2.passes[2].seed_window?.next_seed()),
        (0, 10)
    );
    assert!(!has_arg(&runner2.cargo_specs[2].0, "--seed-tracks-only"));
    Some(())
}

// @WATCH-06
#[test]
fn watch_06_continuous_idle_exploration_persists_non_overlapping_seed_cursors_across_restarts() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch06");
        let scratch = root.join("scratch");
        let log_file = scratch.join("babl-f-signals.jsonl");
        let opts = make_continuous_options(
            &root,
            &scratch,
            &log_file,
            WatchMaxCycles::const_new::<2>(),
            None,
            None,
            None,
        )?;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(606)?);
        let interrupt = AtomicBool::new(false);
        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");

        let mut runner1 = RecordingPreemptRunner::new(
            Arc::clone(&clock),
            20,
            vec![
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify ok"),
                ok(&format!("{OID_S1}\n")),
                ok("dst 0..10 ok"),
                ok(&format!("{OID_S1}\n")),
                ok("dst 10..20 ok"),
                ok(""),
                ok(""),
            ],
        );
        let rep1 =
            execute_watch_with_ports(&opts, &mut runner1, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(rep1.exploration.as_ref().map(|e| e.seed_windows_executed), Some(2));
        assert_eq!((rep1.cleaned_worktrees, rep1.passes.len()), (1, 3));
        let (w0, w1) = (rep1.passes[1].seed_window?, rep1.passes[2].seed_window?);
        assert_eq!(w0, SeedWindow::try_new(0, SeedCount::const_new::<10>())?);
        assert_eq!(w1, SeedWindow::try_new(10, SeedCount::const_new::<10>())?);
        assert_eq!((w0.start_seed(), w0.seed_count().as_u32(), w0.next_seed()), (0, 10, 10));
        assert_eq!((w1.start_seed(), w1.seed_count().as_u32(), w1.next_seed()), (10, 10, 20));
        assert!(has_arg(&runner1.cargo_specs[1].0, "--start-seed"));
        assert!(has_arg(&runner1.cargo_specs[1].0, "0"));
        assert!(!has_arg(&runner1.cargo_specs[1].0, "--seed-tracks-only"));
        assert!(has_arg(&runner1.cargo_specs[2].0, "10"));
        assert!(has_arg(&runner1.cargo_specs[2].0, "--seed-tracks-only"));
        let raw_log_after_p1 = fs::read_to_string(&log_file).ok()?;
        assert!(!raw_log_after_p1.contains("workflow_seed"));
        assert!(!raw_log_after_p1.contains("schedule_seed"));
        assert!(!raw_log_after_p1.contains("fault_seed"));

        assert_watch_06_restarted_process(&opts, &clock, &temp_id, &drain, &interrupt)?;

        let (records, log) = load_signal_log(&log_file).ok()?;
        assert_eq!((records.len(), log.len()), (6, 6));
        assert!(records.iter().all(|rec| rec.format_version == WatchLogFormatVersion::CURRENT));

        let (v1_records, v1_log) = parse_and_replay_signal_log(include_str!(
            "../fixtures/watch_continuous_signal_log_v1.jsonl"
        ))
        .ok()?;
        assert_eq!((v1_records.len(), v1_log.len()), (6, 6));
        assert_eq!(v1_records[3].seed_window.map(SeedWindow::next_seed), Some(20));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-07
#[test]
fn watch_07_periodic_dst_cov_plateau_and_dst_mutants_surviving_mutant_emit_observed_signals() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch07");
        let scratch = root.join("scratch");
        let log_file = scratch.join("babl-f-signals.jsonl");
        let opts = make_continuous_options(
            &root,
            &scratch,
            &log_file,
            WatchMaxCycles::const_new::<2>(),
            Some(WatchProbeCadence::const_new::<1>()),
            Some(WatchProbeCadence::const_new::<2>()),
            None,
        )?;

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(707)?);
        let interrupt = AtomicBool::new(false);
        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");
        let cov_table = "TOTAL  75.00%  80.00%  75.00%  (lines: 150/200)\n";
        let mutant_out = ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(2)),
            "MISSED   crates/symbiote-kernel/src/proofs.rs:42:5: replace == with !=\n",
            "dst-mutants found surviving mutants",
        );

        let mut runner = RecordingPreemptRunner::new(
            Arc::clone(&clock),
            20,
            vec![
                // Cycle 1: StaticVerify + DstSweep[0..10) + DstCovProbe (baseline 150/200)
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify ok"),
                ok(&format!("{OID_S1}\n")),
                ok("dst 0..10 ok"),
                ok(&format!("{OID_S1}\n")),
                ok(cov_table),
                // Cycle 2 (reuses S1 worktree!): DstSweep[10..20) + DstCovProbe (plateau 150/200) + DstMutantsProbe (MISSED), exit cleanup
                ok(&format!("{OID_S1}\n")),
                ok("dst 10..20 ok"),
                ok(&format!("{OID_S1}\n")),
                ok(cov_table),
                ok(&format!("{OID_S1}\n")),
                mutant_out,
                ok(""),
                ok(""),
            ],
        );

        let rep =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        let exp = rep.exploration.as_ref()?;
        assert_eq!(exp.seed_windows_executed, 2);
        assert_eq!(exp.coverage_plateaus_detected, 1);
        assert_eq!(exp.surviving_mutants_detected, 1);

        // Verify diff-scoped `--base <S1>~1` passed to `cargo xtask dst-mutants`.
        let mutants_args = runner
            .cargo_specs
            .iter()
            .find(|(spec, _)| {
                spec.args.as_slice().get(1).map(symbiote_adapter_cli::CommandArg::as_str)
                    == Some("dst-mutants")
            })
            .map(|(spec, _)| spec.args.as_slice())?;
        assert_eq!(mutants_args, &["xtask", "dst-mutants", "--base", &format!("{OID_S1}~1")]);

        let (records, log) = load_signal_log(&log_file).ok()?;
        assert_eq!(records.len(), 6);
        assert_eq!(log.len(), 6);

        let plateau_rec = &records[4];
        assert_eq!(plateau_rec.event.source(), SignalSource::DstCov);
        assert_eq!(plateau_rec.event.status(), ClaimStatus::Observed);
        if let SignalBody::Observation(obs) = plateau_rec.event.body() {
            assert!(obs.summary.as_str().contains("uncovered plateau detected"));
        } else {
            return None;
        }

        let mutant_rec = &records[5];
        assert_eq!(mutant_rec.event.source(), SignalSource::DstMutants);
        assert_eq!(mutant_rec.event.status(), ClaimStatus::Observed);
        if let SignalBody::Observation(obs) = mutant_rec.event.body() {
            let Some(ReproWitness::SurvivingMutant { ref mutant, ref target_crate, .. }) =
                obs.witness
            else {
                return None;
            };
            assert!(mutant.as_str().contains("replace == with !="));
            assert_eq!(target_crate.as_str(), "symbiote-kernel");
        } else {
            return None;
        }

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-08
#[test]
fn watch_08_cycle_window_budget_exhaustion_and_mid_exploration_preemption_clean_worktrees() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch08");
        let scratch = root.join("scratch");
        let log_file = scratch.join("babl-f-signals.jsonl");
        let opts = WatchOptions {
            git_ref: GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: WatchRepoPath::try_new(root.to_string_lossy().into_owned()).ok()?,
            scratch_dir: Some(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?,
            ),
            signal_log_path: Some(
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?,
            ),
            poll_ms: PollIntervalMs::const_new::<10>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<60>(),
            dst_seeds: SeedCount::const_new::<10>(),
            max_passes: WatchMaxPasses::const_new::<2>(),
            cycle_limit: WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<3>()),
            exploration_mode: WatchExplorationMode::Continuous,
            cov_probe_every: Some(WatchProbeCadence::const_new::<1>()),
            mutants_probe_every: None,
            max_window_budget_ms: Some(WatchWindowBudgetMs::const_new::<50>()),
            format: OutputFormat::Json,
        };

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(808)?);
        let interrupt = AtomicBool::new(false);
        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");

        // Each cargo pass advances ManualClock by 50ms -> Cycle 1 StaticVerify consumes all 50ms
        // so DstSweep is timed out by cycle budget (0ms, NOT spawned, seed cursor stays at 0!).
        // Cycle 2 runs DstSweep[0..10), then rev-parse sees S2 -> DstCovProbe PREEMPTED!
        // Cycle 3 pins S2 cleanly (StaticVerify consumes 50ms, DstSweep budget-timed-out).
        let mut runner = RecordingPreemptRunner::new(
            Arc::clone(&clock),
            50,
            vec![
                // Cycle 1: S1 StaticVerify (50ms) -> rev-parse S1 -> cycle budget exhausted before DstSweep
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify s1 ok"),
                ok(&format!("{OID_S1}\n")),
                // Cycle 2 (reuses S1 worktree!): S1 DstSweep[0..10) (50ms) -> rev-parse S2 -> PREEMPT DstCovProbe -> cleanup S1!
                ok(&format!("{OID_S1}\n")),
                ok("dst s1 0..10 ok"),
                ok(&format!("{OID_S2}\n")),
                ok(""),
                ok(""),
                // Cycle 3: pending S2 StaticVerify (50ms) -> rev-parse S2 -> cycle budget exhausted before DstSweep -> exit cleanup S2
                ok(""),
                ok("verify s2 ok"),
                ok(&format!("{OID_S2}\n")),
                ok(""),
                ok(""),
            ],
        );

        let rep =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(rep.stop_reason, WatchStopReason::MaxCyclesReached);
        assert_eq!(rep.preemptions, 1);
        assert_eq!(rep.cleaned_worktrees, 2);
        assert_eq!(rep.passes[0].pass, WatchPassKind::StaticVerify);
        assert_eq!(rep.passes[0].outcome, WatchPassOutcome::Passed);
        assert_eq!(rep.passes[1].pass, WatchPassKind::DstSweep);
        assert_eq!(rep.passes[1].outcome, WatchPassOutcome::TimedOut);
        assert_eq!(rep.passes[1].seed_window, None);
        // Cycle 2 resumed S1 at start_seed=0 because Cycle 1's DstSweep was never run!
        assert_eq!(rep.passes[2].pass, WatchPassKind::DstSweep);
        assert_eq!(rep.passes[2].seed_window?.start_seed(), 0);
        assert_eq!(rep.passes[3].pass, WatchPassKind::DstCovProbe);
        assert_eq!(rep.passes[3].outcome, WatchPassOutcome::Preempted);
        assert_eq!(rep.passes[4].commit_oid.as_str(), OID_S2);
        assert_eq!(rep.passes[4].pass, WatchPassKind::StaticVerify);
        assert_eq!(rep.passes[5].commit_oid.as_str(), OID_S2);
        assert_eq!(rep.passes[5].outcome, WatchPassOutcome::TimedOut);

        // First spawned cargo command received clamped budget_ms == 50.
        assert_eq!(runner.cargo_specs[0].1, Some(50));
        assert_eq!(runner.cargo_specs.len(), 3);

        // Zero leftover scratch worktrees or target directories.
        for entry in fs::read_dir(&scratch).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(WATCH_WORKTREE_PREFIX));
            assert!(!name.starts_with(WATCH_TARGET_PREFIX));
        }

        let (_, log) = load_signal_log(&log_file).ok()?;
        assert_eq!(log.len(), 5);

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// What two continuous cycles on one commit did.
struct TwoCycles {
    /// The Cargo commands and environments of the DST sweeps.
    sweeps: Vec<(CommandSpec, ChildEnvPolicy)>,
    /// The JSONL signal log.
    log: String,
}

impl TwoCycles {
    /// The `--start-seed` value of each sweep.
    fn start_seeds(&self) -> Vec<&str> {
        self.sweeps
            .iter()
            .filter_map(|(spec, _)| {
                let args = spec.args.as_slice();
                let flag = args.iter().position(|arg| arg == "--start-seed")?;
                args.get(flag + 1).map(symbiote_adapter_cli::CommandArg::as_str)
            })
            .collect()
    }
}

/// Run two continuous cycles on one commit. The first sweep returns `first_sweep`, and
/// every other pass succeeds.
fn sweep_twice(name: &str, first_sweep: ProcessOutput) -> Option<TwoCycles> {
    let root = temp_test_dir(name);
    let repo_dir = root.join("repo");
    let log_file = root.join("signals.jsonl");
    drop(init_local_git_repo(&repo_dir)?);
    let opts = make_continuous_options(
        &repo_dir,
        &root.join("scratch"),
        &log_file,
        WatchMaxCycles::const_new::<2>(),
        None,
        None,
        None,
    )?;
    let clock = Arc::new(ManualClock::new());
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::MIN);
    let mut runner = RealGitStubCargoRunner::new(Arc::clone(&clock));
    let verify = ProcessOutput::new(ProcessExit::SUCCESS, "", "");
    runner.cargo_outcomes.extend([Ok(verify), Ok(first_sweep)]);
    let interrupt = AtomicBool::new(false);
    let report =
        execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).ok();
    let log = fs::read_to_string(&log_file).ok();
    drop(fs::remove_dir_all(&root));
    drop(report?);
    let mut sweeps = runner.cargo_specs;
    sweeps.retain(|(spec, _)| spec.args.as_slice().iter().any(|arg| arg == "--start-seed"));
    (sweeps.len() == 2).then_some(TwoCycles { sweeps, log: log? })
}

/// Regression test for `T-BUG-WATCH-CURSOR-SKIPS-UNRUN-SEEDS`.
#[test]
fn a_sweep_that_does_not_build_keeps_its_seed_window() {
    let failure = ProcessOutput::new(
        ProcessExit::Exited(ExitCode::new(1)),
        "",
        "error: could not compile `symbiote-sim` (lib) due to 1 previous error",
    );
    let cycles = sweep_twice("cursor", failure);
    assert!(cycles.is_some(), "the two watch cycles did not complete");
    assert_eq!(
        cycles.as_ref().map(TwoCycles::start_seeds),
        Some(vec!["0", "0"]),
        "seeds 0..10 never ran, but the next sweep does not start at 0"
    );
}

/// Regression test for `T-BUG-WATCH-DST-FAILURE-WITNESS`.
#[test]
fn a_failed_sweep_records_the_failing_seed() {
    let stderr = format!(
        "{}DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cargo xtask dst \
         --profile bounded --start-seed 3 --seeds 1 --trials 8 --filter \
         'test(=seed_window::power_loss)'\" error=Oracle\n",
        "   Compiling symbiote-sim v0.0.0\n".repeat(20)
    );
    let failure = ProcessOutput::new(ProcessExit::Exited(ExitCode::new(1)), "", &stderr);
    let cycles = sweep_twice("witness", failure);
    assert!(cycles.is_some(), "the two watch cycles did not complete");
    let records = cycles.and_then(|cycles| parse_and_replay_signal_log(&cycles.log).ok());
    assert!(records.is_some(), "the signal log does not decode");
    let recorded = records.is_some_and(|(records, _)| {
        records.iter().any(|record| {
            matches!(record.event.body(), SignalBody::Observation(observation)
                if matches!(observation.witness, Some(ReproWitness::DstSeed { seed: 3, .. })))
        })
    });
    assert!(recorded, "the signal log has no witness for failing seed 3");
}

/// A failed sweep that finished its window, with `error` as the text of the failure.
fn finished_sweep_with_error(error: &str) -> ProcessOutput {
    let stdout = "dst: all 32 seed-window tracks finished start_seed=0 seeds=10 trials=8 \
                  (failed: power_loss)\n";
    let stderr = format!(
        "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cargo xtask dst\" \
         error={error}\n"
    );
    ProcessOutput::new(ProcessExit::Exited(ExitCode::new(1)), stdout, &stderr)
}

// @WATCH-15
/// Regression test for `T-BUG-WATCH-STOPS-AT-NON-ASCII-OUTPUT`.
#[test]
fn a_failure_with_an_accented_letter_does_not_stop_the_watch() {
    let plain = sweep_twice("plain-error", finished_sweep_with_error("lost the text cafe"));
    assert_eq!(
        plain.as_ref().map(TwoCycles::start_seeds),
        Some(vec!["0", "10"]),
        "the watch does not run with an ASCII error"
    );

    let accented = sweep_twice("accented-error", finished_sweep_with_error("lost the text café"));

    assert_eq!(
        accented.as_ref().map(TwoCycles::start_seeds),
        Some(vec!["0", "10"]),
        "an accented letter in a failure stopped the watch"
    );
    let parsed = accented.as_ref().and_then(|c| parse_and_replay_signal_log(&c.log).ok());
    assert!(parsed.is_some(), "signal log with escaped accented failure must replay cleanly");
    let has_escaped = parsed.is_some_and(|(records, _)| {
        records.iter().any(|rec| {
            matches!(rec.event.body(), SignalBody::Observation(obs)
                if obs.summary.as_str().contains("caf\\u{e9}"))
        })
    });
    assert!(has_escaped, "signal log must record escaped accented summary");
}

// @WATCH-15
#[test]
fn watch_15_box_drawing_emoji_control_and_overlong_non_ascii_failures_keep_watch_running() {
    let box_stderr = concat!("╭── nextest ──╮\n", "│ FAIL café 😀 \x07\t\u{85} │\n", "╰──╯\n",);
    let box_failure = ProcessOutput::new(ProcessExit::Exited(ExitCode::new(1)), "", box_stderr);
    let box_cycles = sweep_twice("box-drawing-stderr", box_failure);
    assert_eq!(
        box_cycles.as_ref().map(TwoCycles::start_seeds),
        Some(vec!["0", "0"]),
        "box-drawing harness stderr must keep watch running without advancing uncovered cursor"
    );
    let box_parsed = box_cycles.as_ref().and_then(|c| parse_and_replay_signal_log(&c.log).ok());
    assert!(box_parsed.is_some(), "box-drawing signal log must replay cleanly");
    let has_box_escape = box_parsed.is_some_and(|(records, _)| {
        records.iter().any(|rec| {
            matches!(rec.event.body(), SignalBody::Observation(obs)
                if obs.summary.as_str().contains("\\u{256d}")
                    && obs.summary.as_str().contains("\\u{2500}")
                    && obs.summary.as_str().contains("\\u{2502}")
                    && obs.summary.as_str().contains("\\u{e9}")
                    && obs.summary.as_str().contains("\\u{1f600}")
                    && obs.summary.as_str().contains("\\u{256f}"))
        })
    });
    assert!(has_box_escape, "signal log must escape box-drawing, accented, and emoji chars");

    let overlong_error = format!("╭─{}─╯", "é".repeat(120));
    let overlong = sweep_twice("overlong-non-ascii", finished_sweep_with_error(&overlong_error));
    assert_eq!(
        overlong.as_ref().map(TwoCycles::start_seeds),
        Some(vec!["0", "10"]),
        "overlong non-ASCII failure must not stop the watch"
    );
    let overlong_parsed = overlong.as_ref().and_then(|c| parse_and_replay_signal_log(&c.log).ok());
    assert!(overlong_parsed.is_some(), "overlong non-ASCII signal log must replay cleanly");
    if let Some((records, _)) = overlong_parsed {
        let mut seed_3_summaries = Vec::new();
        for rec in &records {
            if let SignalBody::Observation(obs) = rec.event.body() {
                let text = obs.summary.as_str();
                assert!(text.len() <= 512);
                assert!(text.bytes().all(|b| (0x20..=0x7E).contains(&b)));
                // Never end with a partial `\u{...` escape sequence.
                assert!(!text.ends_with('\\'));
                if let Some(last_open) = text.rfind("\\u{") {
                    assert!(
                        text[last_open..].contains('}'),
                        "summary split an escape sequence: {text}"
                    );
                }
                if let Some(ReproWitness::DstSeed {
                    seed: 3,
                    artifact_digest: Some(ref digest),
                    ..
                }) = obs.witness
                {
                    seed_3_summaries.push((
                        &rec.event.commit_oid().as_str()[..12],
                        digest.as_str(),
                        text,
                    ));
                }
            }
        }
        assert_eq!(
            seed_3_summaries.len(),
            1,
            "signal log must record exactly one seed-3 DstSeed witness for overlong failure"
        );
        if let Some(&(short_oid, digest_str, detail)) = seed_3_summaries.first() {
            let expected = format!(
                "sym watch dst_sweep oracle_failed on commit {short_oid}: \
                 track=power_loss seed=3 trials=8 repeats=true \
                 artifact={digest_str} replay=\"cargo xtask dst\" \
                 error=\\u{{256d}}\\u{{2500}}{}",
                "\\u{e9}".repeat(46)
            );
            assert_eq!(expected.len(), 508);
            assert_eq!(detail, expected);
        }
    }
}

// @WATCH-15
#[test]
fn watch_15_structured_dst_error_c1_controls_become_spaces() {
    let c1_control =
        sweep_twice("c1-control-dst-error", finished_sweep_with_error("left\u{85}right"));
    assert_eq!(
        c1_control.as_ref().map(TwoCycles::start_seeds),
        Some(vec!["0", "10"]),
        "structured DST error with C1 control must keep watch running and advance cursor"
    );
    let c1_parsed = c1_control.as_ref().and_then(|c| parse_and_replay_signal_log(&c.log).ok());
    assert!(c1_parsed.is_some(), "C1-control structured DST signal log must replay cleanly");
    if let Some((records, _)) = c1_parsed {
        let mut c1_summaries = Vec::new();
        for rec in &records {
            if let SignalBody::Observation(obs) = rec.event.body()
                && let Some(ReproWitness::DstSeed {
                    seed: 3,
                    artifact_digest: Some(ref digest),
                    ..
                }) = obs.witness
            {
                c1_summaries.push((
                    &rec.event.commit_oid().as_str()[..12],
                    digest.as_str(),
                    obs.summary.as_str(),
                ));
            }
        }
        assert_eq!(
            c1_summaries.len(),
            1,
            "signal log must record exactly one seed-3 DstSeed witness for C1-control error"
        );
        if let Some(&(short_oid, digest_str, detail)) = c1_summaries.first() {
            let expected = format!(
                "sym watch dst_sweep oracle_failed on commit {short_oid}: \
                 track=power_loss seed=3 trials=8 repeats=true \
                 artifact={digest_str} replay=\"cargo xtask dst\" \
                 error=left right"
            );
            assert_eq!(detail, expected);
        }
    }
}

fn assert_dst_seed_witness(
    rec: &symbiote::SignalLogRecord,
    expected_seed: u64,
) -> Option<symbiote_kernel::ArtifactDigest> {
    assert_eq!(rec.event.source(), SignalSource::DstSweep);
    assert_eq!(rec.event.status(), ClaimStatus::Observed);
    assert_eq!(rec.event.linked_tags().len(), 1);
    assert_eq!(rec.event.linked_tags().as_slice()[0].to_string(), "@SIM-30");
    let SignalBody::Observation(obs) = rec.event.body() else {
        return None;
    };
    let Some(ReproWitness::DstSeed { seed, ref scenario, ref artifact_digest }) = obs.witness
    else {
        return None;
    };
    assert_eq!(seed, expected_seed);
    assert_eq!(scenario.to_string(), "@SIM-30");
    let digest = artifact_digest.as_ref()?;
    assert!(digest.as_str().starts_with("sha256:"));
    assert!(obs.summary.as_str().contains(digest.as_str()));
    Some(digest.clone())
}

// @WATCH-10
#[test]
fn watch_10_failed_dst_sweep_emits_seed_and_window_witnesses_persists_bounded_artifact_and_matches_golden_v1()
 {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch10");
        let scratch = root.join("scratch");
        let log_file = root.join("signals.jsonl");
        let opts = make_continuous_options(
            &root,
            &scratch,
            &log_file,
            WatchMaxCycles::const_new::<1>(),
            None,
            None,
            None,
        )?;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(1010)?);
        let interrupt = AtomicBool::new(false);
        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");

        let dst_stdout = "dst: all 32 seed-window tracks finished start_seed=0 seeds=10 trials=8 (failed: continuous_sweep, power_loss)\n";
        let dst_stderr = concat!(
            "   Compiling symbiote-sim v0.0.0\n",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true ",
            "replay=\"cargo xtask dst --profile bounded --start-seed 3 --seeds 1 ",
            "--trials 8 --filter 'test(=seed_window::power_loss)'\" error=Oracle\n",
            "DST-FAILURE track=continuous_sweep start_seed=0 seeds=10 trials=8 ",
            "replay=\"cargo xtask dst --profile bounded --start-seed 0 --seeds 10 ",
            "--trials 8 --filter 'test(=seed_window::continuous_sweep)'\" error=MinFaults",
        );
        let dst_fail =
            ProcessOutput::new(ProcessExit::Exited(ExitCode::new(1)), dst_stdout, dst_stderr);
        let mut runner = RecordingPreemptRunner::new(
            Arc::clone(&clock),
            20,
            vec![
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify ok"),
                ok(&format!("{OID_S1}\n")),
                dst_fail,
                ok(""),
                ok(""),
            ],
        );

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!((report.signals_emitted, report.cleaned_worktrees), (3, 1));
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::OracleFailed);
        assert_eq!(
            report.passes[1].seed_window,
            SeedWindow::try_new(0, SeedCount::const_new::<10>())
        );
        for entry in fs::read_dir(&scratch).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(WATCH_WORKTREE_PREFIX));
            assert!(!name.starts_with(WATCH_TARGET_PREFIX));
        }

        let log_text = fs::read_to_string(&log_file).ok()?;
        let golden_v2 = include_str!("../fixtures/watch_dst_failure_witness_v2.jsonl");
        let parse_lines = |s: &str| {
            s.lines().map(serde_json::from_str::<Value>).collect::<Result<Vec<_>, _>>().ok()
        };
        assert_eq!(parse_lines(&log_text)?, parse_lines(golden_v2)?);

        let (records, log) = parse_and_replay_signal_log(&log_text).ok()?;
        assert_eq!((records.len(), log.len()), (3, 3));
        assert!(records.iter().all(|rec| rec.format_version == WatchLogFormatVersion::CURRENT));
        let d1 = assert_dst_seed_witness(&records[1], 3)?;
        let d2 = assert_dst_seed_witness(&records[2], 0)?;
        assert_eq!(d1, d2);
        assert!(records[1].seed_window.is_none());
        assert_eq!(records[2].seed_window, SeedWindow::try_new(0, SeedCount::const_new::<10>()));

        let store = FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file));
        let ArtifactLookup::Available(bytes) = store.get(&d1) else {
            return None;
        };
        let persisted = String::from_utf8(bytes.clone()).ok()?;
        assert!(persisted.contains("DST-FAILURE track=power_loss seed=3"));
        assert!(persisted.contains("DST-FAILURE track=continuous_sweep start_seed=0 seeds=10"));

        // Corrupt the persisted artifact on disk and confirm a subsequent watch pass repairs it atomically.
        let artifact_path = watch_artifacts_dir(&log_file).join(d1.storage_file_name());
        fs::write(&artifact_path, b"corrupted").ok()?;
        assert_eq!(
            store.get(&d1),
            ArtifactLookup::Unavailable(symbiote_runtime::ArtifactStatus::Invalid)
        );
        let repaired_digest =
            symbiote_babl_runner::watch::persist_pass_output_artifact(&log_file, &temp_id, &bytes)
                .ok()?;
        assert_eq!(repaired_digest, d1);
        assert_eq!(store.get(&d1), ArtifactLookup::Available(bytes));

        let (golden_v2_records, golden_v2_log) = parse_and_replay_signal_log(golden_v2).ok()?;
        assert_eq!((golden_v2_records.len(), golden_v2_log.len()), (3, 3));
        let golden_v1 = include_str!("../fixtures/watch_dst_failure_witness_v1.jsonl");
        let (golden_v1_records, golden_v1_log) = parse_and_replay_signal_log(golden_v1).ok()?;
        assert_eq!((golden_v1_records.len(), golden_v1_log.len()), (3, 3));
        let tampered = golden_v2.replacen("\"format_version\":2", "\"format_version\":3", 1);
        assert!(parse_and_replay_signal_log(&tampered).is_err());

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-11
#[test]
fn watch_11_harness_failures_preserve_seed_cursor_and_bound_retries_until_newer_commit() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch11");
        let scratch = root.join("scratch");
        let log_file = root.join("signals.jsonl");
        let opts = make_continuous_options(
            &root,
            &scratch,
            &log_file,
            WatchMaxCycles::const_new::<5>(),
            None,
            None,
            None,
        )?;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(1111)?);
        let interrupt = AtomicBool::new(false);
        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");

        let partial_dst_fail = ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(1)),
            "dst: incomplete start_seed=0 seeds=10 trials=8: 1/32 seed-window tracks finished (missing: env_policy)\n",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cargo xtask dst --profile bounded --start-seed 3 --seeds 1 --trials 8\" error=Oracle\n",
        );
        let build_fail = ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(1)),
            "",
            "error: could not compile `symbiote-sim` due to 1 previous error\n",
        );

        let mut runner = RecordingPreemptRunner::new(
            Arc::clone(&clock),
            20,
            vec![
                // Cycle 1 on S1: StaticVerify passes, DstSweep fails with partial receipt -> HarnessFailed (1/3)
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify ok"),
                ok(&format!("{OID_S1}\n")),
                partial_dst_fail,
                // Cycle 2 on S1 (reuses S1 worktree!): retries window [0..10), build error -> HarnessFailed (2/3)
                ok(&format!("{OID_S1}\n")),
                build_fail.clone(),
                // Cycle 3 on S1 (reuses S1 worktree!): retries window [0..10), build error -> HarnessFailed (3/3, limit reached)
                ok(&format!("{OID_S1}\n")),
                build_fail,
                // Cycle 4 on S1: rev-parse returns S1, retry ceiling reached -> clears S1 worktree, NO cargo call!
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok(""),
                // Cycle 5 on S2: newer commit arrives -> pins S2, evaluates StaticVerify + DstSweep[0..10), exit cleanup!
                ok(&format!("{OID_S2}\n")),
                ok(""),
                ok("verify s2 ok"),
                ok(&format!("{OID_S2}\n")),
                ok("dst s2 0..10 ok"),
                ok(""),
                ok(""),
            ],
        );

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(report.cycles_executed, 5);
        assert_eq!(report.commits_evaluated, 4);
        assert_eq!(report.cleaned_worktrees, 2);
        assert_eq!(report.last_completed_commit.as_ref().map(GitOid::as_str), Some(OID_S2));
        assert_eq!(report.exploration.as_ref().map(|e| e.seed_windows_executed), Some(1));

        let s1_dst_passes: Vec<&WatchPassRecord> = report
            .passes
            .iter()
            .filter(|p| p.commit_oid.as_str() == OID_S1 && p.pass == WatchPassKind::DstSweep)
            .collect();
        assert_eq!(s1_dst_passes.len(), usize::from(MAX_CONSECUTIVE_HARNESS_FAILURES));
        assert!(
            s1_dst_passes.iter().all(|p| {
                p.outcome == WatchPassOutcome::HarnessFailed && p.seed_window.is_none()
            })
        );

        let s1_start_seeds: Vec<&str> = runner
            .cargo_specs
            .iter()
            .filter_map(|(spec, _)| {
                let args = spec.args.as_slice();
                let flag = args.iter().position(|arg| arg == "--start-seed")?;
                args.get(flag + 1).map(symbiote_adapter_cli::CommandArg::as_str)
            })
            .collect();
        // 3 retried sweeps on S1 (all at 0) + 1 passing sweep on S2 (at 0)
        assert_eq!(s1_start_seeds, vec!["0", "0", "0", "0"]);

        let (records, log) = load_signal_log(&log_file).ok()?;
        assert_eq!((records.len(), log.len()), (6, 6));
        assert!(records[1].seed_window.is_none());
        drop(assert_dst_seed_witness(&records[1], 3)?);
        assert_eq!(records[5].seed_window.map(SeedWindow::next_seed), Some(10));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Regression test for `T-BUG-WATCH-SEED-TRIPLE-MISMATCH`.
///
/// The simulator derives its seeds with `SimulationSeedTriple::from_single_seed`, which
/// never gives a fixed offset such as `10^12` for start seed 0.
#[test]
fn the_log_states_no_seed_that_the_simulator_does_not_use() {
    let success = ProcessOutput::new(ProcessExit::SUCCESS, "", "");
    let cycles = sweep_twice("triple", success);
    assert!(cycles.is_some(), "the two watch cycles did not complete");
    assert!(
        cycles.is_some_and(|cycles| !cycles.log.contains("1000000000000")),
        "the log states a schedule seed that the simulator does not use"
    );
}

fn add_linked_worktree(repo_dir: &Path, worktree_dir: &Path) -> Option<()> {
    let mut git = StdProcessRunner::with_clock(SystemClock::new());
    let add_wt = CommandSpec {
        program: symbiote_adapter_cli::ProgramName::try_new("git".to_owned()).ok()?,
        args: symbiote_adapter_cli::CommandArgs::try_new(vec![
            "-C".to_owned(),
            repo_dir.to_string_lossy().into_owned(),
            "worktree".to_owned(),
            "add".to_owned(),
            "-b".to_owned(),
            "linked-branch".to_owned(),
            worktree_dir.to_string_lossy().into_owned(),
            "main".to_owned(),
        ])
        .ok()?,
        stdin: symbiote_adapter_cli::CommandStdin::empty(),
        working_dir: None,
    };
    let wt_out = git.run_with_timeout(&add_wt, CliTimeoutSecs::const_new::<30>()).ok()?;
    wt_out.exit.is_success().then_some(())
}

fn run_babl_f_default_log_json(
    subcommand: &str,
    checkout: &Path,
    clock: &Arc<ManualClock>,
    temp_id: &ManualTempIdPort,
    drain: &ManualDrainWait,
) -> Option<Value> {
    let checkout_str = checkout.to_string_lossy().into_owned();
    let cmd = parse_cli_args(["babl-f", subcommand, "--repo", &checkout_str, "--json"]).ok()?;
    let json = execute_command_with_ports(
        &cmd,
        StdProcessRunner::with_clock(SystemClock::new()),
        |_| None,
        clock,
        temp_id,
        drain,
    )
    .ok()?;
    serde_json::from_str(&json).ok()
}

/// `@WATCH-09`: `sym watch` and `sym babl-f report` share one durable default
/// signal log below the repository's common Git directory (shared across
/// linked worktrees and outside the system temporary directory) while scratch
/// worktrees stay temporary.
#[test]
fn the_default_signal_log_is_durable() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("default-log");
        let repo_dir = root.join("repo");
        let worktree_dir = root.join("linked-wt");
        let system_temp = root.join("system-temp");
        drop(init_local_git_repo(&repo_dir)?);
        add_linked_worktree(&repo_dir, &worktree_dir)?;

        let mut opts = make_continuous_options(
            &repo_dir,
            &root,
            &root,
            WatchMaxCycles::const_new::<1>(),
            None,
            None,
            None,
        )?;
        opts.scratch_dir = None;
        opts.signal_log_path = None;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(system_temp.clone(), NonZeroU32::MIN);
        let mut runner = RealGitStubCargoRunner::new(Arc::clone(&clock));
        let interrupt = AtomicBool::new(false);
        let main_report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        let main_log_path = PathBuf::from(main_report.signal_log_path.as_str());
        assert!(
            !main_log_path.starts_with(&system_temp),
            "the default signal log must not be in the system temporary directory"
        );
        assert!(
            Path::new(main_report.scratch_dir.as_str()).starts_with(&system_temp),
            "the default scratch directory must remain temporary"
        );
        assert_eq!(
            main_log_path,
            repo_dir.join(".git").join("symbiote").join("babl-f-signals.jsonl")
        );
        assert!(main_log_path.is_file());

        // Linked Git worktree resolves to the exact same common-Git-dir signal log.
        let mut wt_opts = opts;
        wt_opts.repo_path =
            WatchRepoPath::try_new(worktree_dir.to_string_lossy().into_owned()).ok()?;
        let wt_report =
            execute_watch_with_ports(&wt_opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(wt_report.scratch_dir, main_report.scratch_dir);
        let main_canon = fs::canonicalize(&main_log_path).ok()?;
        assert_eq!(
            fs::canonicalize(wt_report.signal_log_path.as_str()).ok(),
            Some(main_canon.clone())
        );

        // `sym babl-f report` from either checkout and `sym babl-f propose` share the default log.
        for checkout in [&repo_dir, &worktree_dir] {
            let rep = run_babl_f_default_log_json("report", checkout, &clock, &temp_id, &drain)?;
            assert_eq!(rep["format_version"].as_u64(), Some(1));
            assert_eq!(rep["subcommand"].as_str(), Some("report"));
            assert_eq!(rep["total_events"].as_u64(), Some(3));
            assert_eq!(
                fs::canonicalize(rep["signal_log"].as_str()?).ok(),
                Some(main_canon.clone())
            );
        }
        let prop = run_babl_f_default_log_json("propose", &repo_dir, &clock, &temp_id, &drain)?;
        assert_eq!(prop["subcommand"].as_str(), Some("propose"));
        assert_eq!(fs::canonicalize(prop["signal_log"].as_str()?).ok(), Some(main_canon));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Regression test for `T-EFF-WATCH-REUSE-COMMIT-BUILD`.
#[test]
fn cycles_on_one_commit_reuse_the_build() {
    let success = ProcessOutput::new(ProcessExit::SUCCESS, "", "");
    let cycles = sweep_twice("rebuild", success);
    assert!(cycles.is_some(), "the two watch cycles did not complete");
    // `cargo xtask dst` builds the simulator below its working directory.
    let builds = cycles.as_ref().map(|cycles| {
        let build = |(spec, env): &(CommandSpec, ChildEnvPolicy)| {
            (spec.working_dir.clone(), env.build_cache().clone())
        };
        cycles.sweeps.iter().map(build).collect::<Vec<_>>()
    });
    assert!(
        builds.is_some_and(|builds| builds[0] == builds[1]),
        "each cycle on one commit builds in new directories"
    );
    let seed_tracks_only_flags = cycles.as_ref().map(|cycles| {
        cycles
            .sweeps
            .iter()
            .map(|(spec, _)| spec.args.as_slice().iter().any(|arg| arg == "--seed-tracks-only"))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        seed_tracks_only_flags,
        Some(vec![false, true]),
        "window 1 must run the full suite and window 2 must run --seed-tracks-only"
    );
}

fn commit_file_to_repo(
    repo_dir: &Path,
    filename: &str,
    content: &str,
    message: &str,
) -> Option<GitOid> {
    let mut runner = StdProcessRunner::with_clock(SystemClock::new());
    let run_git = |r: &mut StdProcessRunner<SystemClock>, args: &[&str]| -> Option<ProcessOutput> {
        let mut full = vec!["-C".to_owned(), repo_dir.to_string_lossy().into_owned()];
        full.extend(args.iter().map(|s| (*s).to_owned()));
        let spec = CommandSpec {
            program: symbiote_adapter_cli::ProgramName::try_new("git".to_owned()).ok()?,
            args: symbiote_adapter_cli::CommandArgs::try_new(full).ok()?,
            stdin: symbiote_adapter_cli::CommandStdin::empty(),
            working_dir: None,
        };
        let out = r.run_with_timeout(&spec, CliTimeoutSecs::const_new::<30>()).ok()?;
        out.exit.is_success().then_some(out)
    };
    fs::write(repo_dir.join(filename), content).ok()?;
    drop(run_git(&mut runner, &["add", filename])?);
    drop(run_git(&mut runner, &["commit", "-m", message])?);
    let rev = run_git(&mut runner, &["rev-parse", "main"])?;
    GitOid::try_new(rev.stdout).ok()
}

struct BoundedScratchAuditRunner {
    git_runner: StdProcessRunner<SystemClock>,
    repo_dir: PathBuf,
    scratch_dir: PathBuf,
    cargo_specs: Vec<(CommandSpec, ChildEnvPolicy)>,
    max_active_worktrees: usize,
    max_active_targets: usize,
    advance_after_cargo_call: Option<usize>,
    fail_rev_parse_after_cargo_call: Option<usize>,
    advanced: bool,
    clock: Arc<ManualClock>,
}

impl BoundedScratchAuditRunner {
    fn count_active_dirs(&self) -> (usize, usize) {
        let mut wt = 0usize;
        let mut target = 0usize;
        if let Ok(entries) = fs::read_dir(&self.scratch_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(WATCH_WORKTREE_PREFIX) {
                    wt += 1;
                } else if name.starts_with(WATCH_TARGET_PREFIX) {
                    target += 1;
                }
            }
        }
        (wt, target)
    }
}

impl ProcessRunner for BoundedScratchAuditRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if self.fail_rev_parse_after_cargo_call.is_some_and(|n| self.cargo_specs.len() >= n)
            && spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str)
                == Some("rev-parse")
        {
            return Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(128)),
                "",
                "simulated ref disappearance",
            ));
        }
        self.git_runner.run(spec)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        if self.fail_rev_parse_after_cargo_call.is_some_and(|n| self.cargo_specs.len() >= n)
            && spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str)
                == Some("rev-parse")
        {
            return Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(128)),
                "",
                "simulated ref disappearance",
            ));
        }
        self.git_runner.run_with_timeout(spec, timeout)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let (wt, target) = self.count_active_dirs();
        self.max_active_worktrees = self.max_active_worktrees.max(wt);
        self.max_active_targets = self.max_active_targets.max(target);
        self.cargo_specs.push((spec.clone(), env_policy.clone()));
        let _ = self.clock.advance_millis(25);
        if !self.advanced
            && self.advance_after_cargo_call.is_some_and(|n| self.cargo_specs.len() == n)
        {
            self.advanced = true;
            drop(commit_file_to_repo(&self.repo_dir, "second.txt", "v2\n", "Second commit"));
        }
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")))
    }
}

// @WATCH-12
#[test]
fn watch_12_continuous_cycles_reuse_commit_build_switch_to_seed_tracks_only_and_bound_active_worktrees()
 {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch12");
        let repo_dir = root.join("repo");
        let scratch_dir = root.join("scratch");
        let log_file = root.join("signals.jsonl");
        let oid_s1 = init_local_git_repo(&repo_dir)?;

        let opts = make_continuous_options(
            &repo_dir,
            &scratch_dir,
            &log_file,
            WatchMaxCycles::const_new::<3>(),
            None,
            None,
            None,
        )?;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(1212)?);
        let interrupt = AtomicBool::new(false);

        // Cycles 1 & 2 evaluate S1 (reusing worktree + target; cycle 2 adds --seed-tracks-only).
        // After cargo call 3 (cycle 2's dst sweep), main advances to S2 -> Cycle 3 replaces S1
        // before pinning S2 and runs full suite (no --seed-tracks-only) for S2's first window.
        let mut runner = BoundedScratchAuditRunner {
            git_runner: StdProcessRunner::with_clock(SystemClock::new()),
            repo_dir: repo_dir.clone(),
            scratch_dir: scratch_dir.clone(),
            cargo_specs: Vec::new(),
            max_active_worktrees: 0,
            max_active_targets: 0,
            advance_after_cargo_call: Some(3),
            fail_rev_parse_after_cargo_call: None,
            advanced: false,
            clock: Arc::clone(&clock),
        };

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        assert_eq!(report.stop_reason, WatchStopReason::MaxCyclesReached);
        assert_eq!(report.cleaned_worktrees, 2);
        assert_eq!(runner.max_active_worktrees, 1);
        assert_eq!(runner.max_active_targets, 1);
        assert_eq!(runner.cargo_specs.len(), 5);

        let build_of = |idx: usize| {
            (
                runner.cargo_specs[idx].0.working_dir.clone(),
                runner.cargo_specs[idx].1.build_cache().clone(),
            )
        };
        // Cycle 1 verify (0), Cycle 1 dst[0..10) (1), Cycle 2 dst[10..20) (2) all share S1 build.
        assert_eq!(build_of(0), build_of(1));
        assert_eq!(build_of(1), build_of(2));
        // Cycle 3 verify (3) and Cycle 3 dst[0..10) (4) share S2 build, distinct from S1.
        assert_ne!(build_of(2), build_of(3));
        assert_eq!(build_of(3), build_of(4));

        assert!(!runner.cargo_specs[1].0.args.as_slice().iter().any(|a| a == "--seed-tracks-only"));
        assert!(runner.cargo_specs[2].0.args.as_slice().iter().any(|a| a == "--seed-tracks-only"));
        assert!(!runner.cargo_specs[4].0.args.as_slice().iter().any(|a| a == "--seed-tracks-only"));
        assert_ne!(report.last_completed_commit.as_ref(), Some(&oid_s1));
        assert_eq!(runner.count_active_dirs(), (0, 0));

        // Second listener fails mid-loop on Cycle 2 rev-parse -> active build is still removed cleanly.
        let mut err_runner = BoundedScratchAuditRunner {
            git_runner: StdProcessRunner::with_clock(SystemClock::new()),
            repo_dir,
            scratch_dir: scratch_dir.clone(),
            cargo_specs: Vec::new(),
            max_active_worktrees: 0,
            max_active_targets: 0,
            advance_after_cargo_call: None,
            fail_rev_parse_after_cargo_call: Some(1),
            advanced: false,
            clock: Arc::clone(&clock),
        };
        let err_res =
            execute_watch_with_ports(&opts, &mut err_runner, &clock, &temp_id, &drain, &interrupt);
        assert!(err_res.is_err());
        assert!(
            err_runner.cargo_specs[0].0.args.as_slice().iter().any(|a| a == "--seed-tracks-only"),
            "restarted listener on S2 must keep --seed-tracks-only after S2's first completed window"
        );
        assert_eq!(err_runner.count_active_dirs(), (0, 0));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_sim_37_babl_f_report(
    repo_dir: &Path,
    log_file: &Path,
    track: &str,
    clock: &Arc<ManualClock>,
    temp_id: &ManualTempIdPort,
    drain: &ManualDrainWait,
) -> Option<()> {
    let log_str = log_file.to_string_lossy().into_owned();
    let repo_str = repo_dir.to_string_lossy().into_owned();
    let cmd = parse_cli_args([
        "babl-f",
        "report",
        "--repo",
        &repo_str,
        "--signal-log",
        &log_str,
        "--json",
    ])
    .ok()?;
    let report_json = execute_command_with_ports(
        &cmd,
        StdProcessRunner::with_clock(SystemClock::new()),
        |_| None,
        clock,
        temp_id,
        drain,
    )
    .ok()?;
    let parsed: Value = serde_json::from_str(&report_json).ok()?;
    assert_eq!(parsed["format_version"].as_u64(), Some(1));
    assert_eq!(parsed["subcommand"].as_str(), Some("report"));
    assert_eq!(parsed["total_events"].as_u64(), Some(3));
    assert!(parsed["clusters"].as_array()?.iter().any(|cluster| {
        cluster["representative_witness"]["witness_kind"].as_str() == Some("dst_seed")
            && cluster["representative_witness"]["seed"].as_u64() == Some(3)
            && cluster["sample_summary"].as_str().is_some_and(|s| s.contains(track))
    }));
    assert!(parsed["orthogonal_challenges"].as_array()?.iter().any(|ch| {
        ch["kind"].as_str() == Some("disconfirming_counterexample")
            && ch["witness"]["witness_kind"].as_str() == Some("dst_seed")
            && ch["witness"]["seed"].as_u64() == Some(3)
            && ch["summary"].as_str().is_some_and(|s| s.contains(track))
    }));
    Some(())
}

fn run_sim_37_canary_track(label: &str, track: &str, marker: &str) -> Option<()> {
    let root = temp_test_dir(&format!("sim37-{label}"));
    let repo_dir = root.join("repo");
    let scratch_dir = root.join("scratch");
    let log_file = root.join("babl-f-signals.jsonl");
    let commit_oid = init_local_git_repo(&repo_dir)?;

    let mut opts = make_continuous_options(
        &repo_dir,
        &scratch_dir,
        &log_file,
        WatchMaxCycles::const_new::<2>(),
        None,
        None,
        None,
    )?;
    opts.dst_seeds = SeedCount::const_new::<2>();

    let expected_replay = format!(
        "cargo xtask dst --profile bounded --start-seed 3 --seeds 1 --trials 8 --filter 'test(=seed_window::{track})'"
    );
    let dst_failure_line = format!(
        "DST-FAILURE track={track} seed=3 trials=8 repeats=true replay=\"{expected_replay}\" error={marker}"
    );

    let clock = Arc::new(ManualClock::new());
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let temp_id = ManualTempIdPort::new(root.join("tmp"), NonZeroU32::MIN);
    let mut runner = RealGitStubCargoRunner::new(Arc::clone(&clock));
    runner.cargo_outcomes.push_back(Ok(ProcessOutput::new(
        ProcessExit::SUCCESS,
        "verify: passed\n",
        "",
    )));
    runner.cargo_outcomes.push_back(Ok(ProcessOutput::new(
        ProcessExit::SUCCESS,
        "dst: all 39 seed-window tracks ran start_seed=0 seeds=2 trials=8\n",
        "",
    )));
    runner.cargo_outcomes.push_back(Ok(ProcessOutput::new(
        ProcessExit::Exited(ExitCode::const_new::<1>()),
        format!("dst: all 39 seed-window tracks finished start_seed=2 seeds=2 trials=8 (failed: {track})\n"),
        format!("{dst_failure_line}\n"),
    )));

    let interrupt = AtomicBool::new(false);
    let report =
        execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).ok()?;
    assert_eq!(report.stop_reason, WatchStopReason::MaxCyclesReached);
    assert_eq!(report.cycles_executed, 2);
    assert_eq!(report.passes.len(), 3);
    assert_eq!(report.passes[0].pass, WatchPassKind::StaticVerify);
    assert_eq!(report.passes[0].outcome, WatchPassOutcome::Passed);
    assert_eq!(report.passes[1].pass, WatchPassKind::DstSweep);
    assert_eq!(report.passes[1].outcome, WatchPassOutcome::Passed);
    assert_eq!(report.passes[1].seed_window.map(SeedWindow::start_seed), Some(0));
    assert_eq!(report.passes[2].pass, WatchPassKind::DstSweep);
    assert_eq!(report.passes[2].outcome, WatchPassOutcome::OracleFailed);
    assert_eq!(report.passes[2].seed_window.map(SeedWindow::start_seed), Some(2));
    assert_eq!(report.passes[2].commit_oid, commit_oid);

    let (records, signal_log) = load_signal_log(&log_file).ok()?;
    assert_eq!((records.len(), signal_log.len()), (3, 3));
    let failed_rec = &records[2];
    assert_eq!(failed_rec.format_version, WatchLogFormatVersion::CURRENT);
    assert_eq!(failed_rec.event.source(), SignalSource::DstSweep);
    assert_eq!(failed_rec.event.status(), ClaimStatus::Observed);
    let SignalBody::Observation(obs) = failed_rec.event.body() else {
        return None;
    };
    assert!(obs.summary.as_str().contains(&format!("track={track}")));
    assert!(obs.summary.as_str().contains("seed=3"));
    assert!(obs.summary.as_str().contains(&format!("replay=\"{expected_replay}\"")));
    assert!(obs.summary.as_str().contains(marker));
    let Some(ReproWitness::DstSeed { seed, scenario, artifact_digest }) = &obs.witness else {
        return None;
    };
    assert_eq!(*seed, 3);
    assert_eq!(scenario.to_string(), "@SIM-30");
    let digest = artifact_digest.as_ref()?;
    assert!(watch_artifacts_dir(&log_file).join(digest.storage_file_name()).is_file());

    assert_sim_37_babl_f_report(&repo_dir, &log_file, track, &clock, &temp_id, &drain)?;

    let remaining_wt = fs::read_dir(&scratch_dir)
        .ok()?
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with(WATCH_WORKTREE_PREFIX));
    assert!(!remaining_wt, "scratch worktree remained after watch exit");
    drop(fs::remove_dir_all(&root));
    Some(())
}

/// `@SIM-37`: continuous `sym watch` over planted kernel (`kernel_commands`),
/// file store (`durable_worlds`), and app (`app_crash_and_resume`) defects
/// passes window 1 `[0..2)`, fails window 2 `[2..4)` at seed 3, records a
/// `DstSeed` witness with the exact replay command, and surfaces the finding
/// in `sym babl-f report --json` while removing scratch worktrees cleanly.
#[test]
fn sim_37_planted_defect_canary_surfaces_dst_seed_witness_across_tracks() {
    for (label, track, marker) in [
        ("kernel", "kernel_commands", "canary_kernel_defect"),
        ("file-store", "durable_worlds", "canary_file_store_defect"),
        ("app", "app_crash_and_resume", "canary_app_defect"),
    ] {
        assert_eq!(run_sim_37_canary_track(label, track, marker), Some(()));
    }
}

type FirstCargoHook = Box<dyn FnOnce(&Path)>;

struct MidPassConcurrentWatchRunner {
    inner: RealGitStubCargoRunner,
    on_first_cargo: Option<FirstCargoHook>,
}

impl ProcessRunner for MidPassConcurrentWatchRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.inner.run(spec)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if let Some(callback) = self.on_first_cargo.take()
            && let Some(wd) = spec.working_dir.as_ref()
        {
            callback(Path::new(wd.as_str()));
        }
        self.inner.run_with_env_policy(spec, env_policy, timeout, budget_ms, cancelled)
    }
}

struct Watch13ProbeOutcome {
    other_repo_scratch: Option<WatchScratchDir>,
    contention_err: Option<RunnerError>,
    worktree_kept: bool,
}

fn make_watch_13_default_opts(repo: &Path, root: &Path) -> Option<WatchOptions> {
    let mut opts = make_continuous_options(
        repo,
        root,
        root,
        WatchMaxCycles::const_new::<1>(),
        None,
        None,
        None,
    )?;
    opts.scratch_dir = None;
    opts.signal_log_path = None;
    opts.max_passes = WatchMaxPasses::const_new::<1>();
    opts.exploration_mode = WatchExplorationMode::SinglePass;
    Some(opts)
}

fn verify_watch_13_post_exit_cleanup(
    opts_wt_a: &WatchOptions,
    expected_scratch: &WatchScratchDir,
    clock: &Arc<ManualClock>,
    temp_id: &ManualTempIdPort,
    drain: &ManualDrainWait,
) -> Option<()> {
    let stale_wt =
        Path::new(expected_scratch.as_str()).join(format!("{WATCH_WORKTREE_PREFIX}stale"));
    let stale_tgt =
        Path::new(expected_scratch.as_str()).join(format!("{WATCH_TARGET_PREFIX}stale"));
    fs::create_dir_all(&stale_wt).ok()?;
    fs::create_dir_all(&stale_tgt).ok()?;
    let mut runner_after = RealGitStubCargoRunner::new(Arc::clone(clock));
    let interrupt = AtomicBool::new(false);
    let report_wt_a =
        execute_watch_with_ports(opts_wt_a, &mut runner_after, clock, temp_id, drain, &interrupt)
            .ok()?;
    assert_eq!(report_wt_a.scratch_dir, *expected_scratch);
    assert!(!stale_wt.exists());
    assert!(!stale_tgt.exists());
    assert_eq!(report_wt_a.cleaned_worktrees, 2);
    Some(())
}

/// `@WATCH-13`: Distinct repositories receive separate default scratch directories
/// keyed by canonical common Git directory, linked worktrees share their parent
/// repository's default scratch directory, and a concurrent watcher targeting a
/// locked scratch directory fails closed before removing any worktrees or targets.
#[test]
fn watch_13_per_repo_default_scratch_isolation_and_exclusive_lock_contention() {
    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch13");
        let repo_a = root.join("repo-a");
        let wt_a = root.join("repo-a-linked-wt");
        let repo_b = root.join("repo-b");
        let system_temp = root.join("system-temp");
        drop(init_local_git_repo(&repo_a)?);
        add_linked_worktree(&repo_a, &wt_a)?;
        drop(init_local_git_repo(&repo_b)?);

        let opts_a = make_watch_13_default_opts(&repo_a, &root)?;
        let opts_wt_a = make_watch_13_default_opts(&wt_a, &root)?;
        let opts_b = make_watch_13_default_opts(&repo_b, &root)?;

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id_a = ManualTempIdPort::new(system_temp.clone(), NonZeroU32::MIN);
        let temp_id_b =
            ManualTempIdPort::new(system_temp.clone(), NonZeroU32::MIN.saturating_add(1));
        let temp_id_c =
            ManualTempIdPort::new(system_temp.clone(), NonZeroU32::MIN.saturating_add(2));

        let probe = Arc::new(std::sync::Mutex::new(Watch13ProbeOutcome {
            other_repo_scratch: None,
            contention_err: None,
            worktree_kept: false,
        }));
        let probe_cb = Arc::clone(&probe);
        let clock_cb = Arc::clone(&clock);
        let opts_wt_a_cb = opts_wt_a.clone();
        let mut runner_a = MidPassConcurrentWatchRunner {
            inner: RealGitStubCargoRunner::new(Arc::clone(&clock)),
            on_first_cargo: Some(Box::new(move |active_wt: &Path| {
                let wait = ManualDrainWait::new(Arc::clone(&clock_cb));
                let interrupt = AtomicBool::new(false);
                let mut runner_b = RealGitStubCargoRunner::new(Arc::clone(&clock_cb));
                let other_watch = execute_watch_with_ports(
                    &opts_b,
                    &mut runner_b,
                    &clock_cb,
                    &temp_id_b,
                    &wait,
                    &interrupt,
                );
                let mut runner_c = RealGitStubCargoRunner::new(Arc::clone(&clock_cb));
                let err_c = execute_watch_with_ports(
                    &opts_wt_a_cb,
                    &mut runner_c,
                    &clock_cb,
                    &temp_id_c,
                    &wait,
                    &interrupt,
                )
                .err();
                if let Ok(mut guard) = probe_cb.lock() {
                    guard.other_repo_scratch = other_watch.ok().map(|r| r.scratch_dir);
                    guard.contention_err = err_c;
                    guard.worktree_kept = active_wt.is_dir();
                }
            })),
        };

        let interrupt = AtomicBool::new(false);
        let report_a = execute_watch_with_ports(
            &opts_a,
            &mut runner_a,
            &clock,
            &temp_id_a,
            &drain,
            &interrupt,
        )
        .ok()?;

        let expected_root = system_temp.join(WATCH_SCRATCH_ROOT_DIR_NAME);
        assert!(Path::new(report_a.scratch_dir.as_str()).starts_with(&expected_root));
        let outcome = probe.lock().ok()?;
        let scratch_b = outcome.other_repo_scratch.clone()?;
        assert!(Path::new(scratch_b.as_str()).starts_with(&expected_root));
        assert_ne!(report_a.scratch_dir, scratch_b);
        assert!(outcome.worktree_kept);
        let err_c = outcome.contention_err.clone()?;
        drop(outcome);
        assert!(
            matches!(err_c, RunnerError::ScratchDirLocked { ref scratch_dir } if scratch_dir == report_a.scratch_dir.as_str()),
            "expected ScratchDirLocked for repo_a scratch dir, got {err_c:?}"
        );

        verify_watch_13_post_exit_cleanup(
            &opts_wt_a,
            &report_a.scratch_dir,
            &clock,
            &temp_id_a,
            &drain,
        )?;

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-14
#[test]
fn watch_14_failed_dst_sweep_over_limit_selects_round_robin_emits_overflow_notice_and_advances_cursor()
 {
    use core::fmt::Write as _;

    let checked = (|| -> Option<()> {
        let root = temp_test_dir("watch14");
        let scratch = root.join("scratch");
        let log_file = root.join("signals.jsonl");
        let opts = make_continuous_options(
            &root,
            &scratch,
            &log_file,
            WatchMaxCycles::const_new::<1>(),
            None,
            None,
            None,
        )?;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::new(1014)?);
        let interrupt = AtomicBool::new(false);
        let ok = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");

        let mut dst_stderr = String::new();
        for track in 0..9u8 {
            for seed in 0..8u64 {
                let _ = writeln!(
                    dst_stderr,
                    "DST-FAILURE track=track_{track} seed={seed} trials=4 repeats=true \
                     replay=\"cargo xtask dst --profile bounded --start-seed {seed} --seeds 1 \
                     --trials 4 --filter 'test(=seed_window::track_{track})'\" error=Oracle"
                );
            }
        }
        let dst_stdout = "dst: all 9 seed-window tracks finished start_seed=0 seeds=10 trials=4 (failed: track_0, track_1, track_2, track_3, track_4, track_5, track_6, track_7, track_8)\n";
        let dst_fail =
            ProcessOutput::new(ProcessExit::Exited(ExitCode::new(1)), dst_stdout, dst_stderr);
        let mut runner = RecordingPreemptRunner::new(
            Arc::clone(&clock),
            20,
            vec![
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify ok"),
                ok(&format!("{OID_S1}\n")),
                dst_fail,
                ok(""),
                ok(""),
            ],
        );

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(report.signals_emitted, 1 + 64 + 1);
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::OracleFailed);
        assert_eq!(
            report.passes[1].seed_window,
            SeedWindow::try_new(0, SeedCount::const_new::<10>())
        );

        let log_text = fs::read_to_string(&log_file).ok()?;
        let (records, log) = parse_and_replay_signal_log(&log_text).ok()?;
        assert_eq!((records.len(), log.len()), (66, 66));

        for track in 0..9u8 {
            let needle = format!("track=track_{track} ");
            let count = records[1..=64]
                .iter()
                .filter(|rec| {
                    matches!(
                        rec.event.body(),
                        SignalBody::Observation(obs) if obs.summary.as_str().contains(&needle)
                    )
                })
                .count();
            assert_eq!(count, if track == 0 { 8 } else { 7 });
        }

        let SignalBody::Observation(overflow_obs) = records[65].event.body() else {
            return None;
        };
        assert!(matches!(overflow_obs.witness, Some(ReproWitness::ArtifactEvidence { .. })));
        let summary = overflow_obs.summary.as_str();
        assert!(summary.contains("72 printed DST failures (64 recorded, 8 omitted)"));
        assert!(summary.contains(
            "omitted_tracks(8)=track_1,track_2,track_3,track_4,track_5,track_6,track_7,track_8"
        ));

        drop(fs::remove_dir_all(&root));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @WATCH-07
#[test]
fn verify_only_watch_skips_periodic_probes_without_seed_windows() {
    let root = temp_test_dir("verify-only");
    let scratch = root.join("scratch");
    let log = root.join("signals.jsonl");
    let parsed = parse_cli_args([
        "watch",
        "--continuous",
        "--max-cycles",
        "3",
        "--max-passes",
        "1",
        "--cov-probe-every",
        "1",
        "--mutants-probe-every",
        "1",
        "--repo",
        &root.to_string_lossy(),
        "--scratch-dir",
        &scratch.to_string_lossy(),
        "--signal-log",
        &log.to_string_lossy(),
    ]);
    assert!(matches!(parsed, Ok(CliCommand::Watch(_))), "watch options must parse");
    let Ok(CliCommand::Watch(opts)) = parsed else {
        return;
    };
    let clock = Arc::new(ManualClock::new());
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let temp_id = ManualTempIdPort::new(root.clone(), NonZeroU32::MIN);
    // Every ref lookup returns the same commit. Other commands ignore the output.
    let outputs = (0..12).map(|_| ProcessOutput::new(ProcessExit::SUCCESS, OID_S1, "")).collect();
    let mut runner = RecordingPreemptRunner::new(Arc::clone(&clock), 30, outputs);
    let report = execute_watch_with_ports(
        &opts,
        &mut runner,
        &clock,
        &temp_id,
        &drain,
        &AtomicBool::new(false),
    );
    drop(fs::remove_dir_all(&root));
    assert!(report.is_ok(), "watch failed: {report:?}");
    let Ok(report) = report else {
        return;
    };
    assert_eq!(report.cycles_executed, 3);
    let passes = runner
        .cargo_specs
        .iter()
        .map(|(spec, _)| {
            spec.args
                .as_slice()
                .iter()
                .map(symbiote_adapter_cli::CommandArg::as_str)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        passes,
        vec![vec!["xtask", "verify"]],
        "verify-only watch ran unexpected passes without a seed window"
    );
}
