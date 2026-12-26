//! Lockstep Gherkin scenario integration tests for `spec/features/watch.feature`
//! (`@WATCH-01`..`@WATCH-05`).

#![forbid(unsafe_code)]

use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use symbiote::{
    CliCommand, CliOutputFormatVersion, CliParseError, DEFAULT_WATCH_DST_SEEDS,
    DEFAULT_WATCH_MAX_PASSES, DEFAULT_WATCH_PASS_BUDGET_SECS, DEFAULT_WATCH_POLL_MS,
    DEFAULT_WATCH_REF, GitRefName, OutputFormat, PollIntervalMs, SeedCount, SignalLogPath,
    WATCH_TARGET_PREFIX, WATCH_WORKTREE_PREFIX, WatchCycleLimit, WatchMaxCycles, WatchMaxPasses,
    WatchOptions, WatchPassBudgetSecs, WatchPassKind, WatchPassOutcome, WatchPassRecord,
    WatchRepoPath, WatchReport, WatchScratchDir, WatchStopReason, execute_command_with_ports,
    execute_watch_with_ports, format_watch_report, load_signal_log, parse_and_replay_signal_log,
    parse_cli_args,
};
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner, SharedBuildCacheMode, StdProcessRunner,
};
use symbiote_babl::{ClaimStatus, FormatVersion, GitOid};
use symbiote_event_log::EventId;
use symbiote_runtime::{ManualClock, ManualDrainWait, ManualTempIdPort, SystemClock};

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
        assert_eq!(report.passes[0].outcome, WatchPassOutcome::Failed);
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::TimedOut);

        let (records, signal_log) =
            load_signal_log(Path::new(report.signal_log_path.as_str())).ok()?;
        assert_eq!(records.len(), 2);
        assert_eq!(signal_log.len(), 2);
        for rec in &records {
            assert_eq!(rec.format_version, FormatVersion::V1);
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
            && spec.args.as_slice().get(2).map(String::as_str) == Some("worktree")
            && spec.args.as_slice().get(3).map(String::as_str) == Some("add")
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

// @WATCH-05
#[test]
fn watch_05_golden_v1_json_report_and_jsonl_signal_log_match_and_fail_closed_on_tampering() {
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
                },
                WatchPassRecord {
                    commit_oid: oid,
                    pass: WatchPassKind::DstSweep,
                    outcome: WatchPassOutcome::Passed,
                    elapsed_ms: 340,
                    event_id: Some(EventId::try_new(7, 2).ok()?),
                },
            ],
        };

        let rendered: Value =
            serde_json::from_str(&format_watch_report(&report, OutputFormat::Json)).ok()?;
        let golden: Value =
            serde_json::from_str(include_str!("../fixtures/watch_output_v1.json")).ok()?;
        assert_eq!(rendered, golden);
        assert_eq!(
            rendered["format_version"].as_u64(),
            Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
        );

        let golden_jsonl = include_str!("../fixtures/watch_signal_log_v1.jsonl");
        let (records, log) = parse_and_replay_signal_log(golden_jsonl).ok()?;
        assert_eq!(records.len(), 2);
        assert_eq!(log.len(), 2);

        let bad_v0 = golden_jsonl.replacen("\"format_version\":1", "\"format_version\":0", 1);
        assert!(parse_and_replay_signal_log(&bad_v0).is_err());

        let bad_v2 = golden_jsonl.replacen("\"format_version\":1", "\"format_version\":2", 1);
        assert!(parse_and_replay_signal_log(&bad_v2).is_err());

        // Exercise full CLI parse -> execute_command_with_ports -> JSON report wiring.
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
                ok(&format!("{OID_S1}\n")),
                ok(""),
                ok("verify ok"),
                ok(""),
                ok(""),
            ]),
        };
        let cli_json =
            execute_command_with_ports(&cli_cmd, runner, |_| None, &clock, &temp_id, &drain)
                .ok()?;
        let parsed_cli: Value = serde_json::from_str(&cli_json).ok()?;
        assert_eq!(parsed_cli["format_version"].as_u64(), Some(1));
        assert_eq!(parsed_cli["stop_reason"].as_str(), Some("completed_once"));
        drop(fs::remove_dir_all(&root));

        Some(())
    })();
    assert_eq!(checked, Some(()));
}
