use core::num::{NonZeroU8, NonZeroU16, NonZeroU32};
use core::str::FromStr;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use proptest::prelude::*;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner, SharedBuildCacheMode,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, LinkedTags,
    MutantSpec, ObservationPayload, PreventionLayer, ReproWitness, RequirementTag, RuleId,
    SignalBody, SignalEventParams, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_event_log::EventId;
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError};
use symbiote_runtime::{
    ArtifactLookup, ArtifactStore, FileArtifactStore, ManualClock, ManualDrainWait,
    ManualTempIdPort,
};
use verin::Predicate as _;

use symbiote_babl_runner::error::RunnerError;
use symbiote_babl_runner::types::{OutputFormat, PollIntervalMs, SeedCount};
use symbiote_babl_runner::watch::{
    CommitBuildCache, CommitExplorationState, CommonGitDir, DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS,
    DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_PASS_BUDGET_SECS, DEFAULT_WATCH_POLL_MS,
    DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO, DstCovReading, DstCovReadingError, DstFailureOverflow,
    DstFailureScope, GitRefName, LockedWatchScratchDir, MAX_CONSECUTIVE_HARNESS_FAILURES,
    MAX_PARSED_DST_FAILURES, MAX_SEED_CURSOR, MAX_SIGNAL_SUMMARY_BYTES, MAX_WATCH_CYCLES,
    MAX_WATCH_PASS_OUTPUT_BYTES, MAX_WATCH_PASSES, MAX_WATCH_PROBE_CADENCE,
    MAX_WATCH_WINDOW_BUDGET_MS, SafeGitRef, SafeGitRefError, SeedWindow, SeedWindowError,
    SignalLogPath, SignalLogRecord, WATCH_ARTIFACTS_DIR_NAME, WATCH_DST_FAILURE_TAG,
    WATCH_PRODUCER_ID, WATCH_SCRATCH_LOCK_FILE_NAME, WATCH_SCRATCH_ROOT_DIR_NAME,
    WATCH_SIGNAL_LOG_DIR_NAME, WATCH_SIGNAL_LOG_FILE_NAME, WATCH_TARGET_PREFIX,
    WATCH_WORKTREE_PREFIX, WatchBuildCacheAction, WatchCycleLimit, WatchDstSweepScope,
    WatchExplorationMode, WatchLogFormatVersion, WatchMaxCycles, WatchMaxPasses, WatchOptions,
    WatchPassBudgetSecs, WatchPassKind, WatchPassOutcome, WatchProbeCadence, WatchRepoPath,
    WatchScratchDir, WatchSignalLogDecodeError, WatchStopReason, WatchWindowBudgetMs,
    allows_harness_retry, append_signal_line_with_io, bounded_output_split_budgets,
    build_causal_parents, build_linked_tags, build_watch_command_spec,
    classify_nonzero_pass_outcome, collect_pass_artifacts_with_tag, default_scratch_dir_under,
    default_signal_log_path, default_watch_scratch_dir, emit_signal_record_from_parts,
    encode_observation_record_json, encode_repro_witness_json, execute_watch_dyn_with_cargo,
    execute_watch_with_ports, extract_mutant_crate_name_with_fallback, format_bounded_pass_output,
    format_pass_summary, has_dst_finished_window_receipt, load_signal_log,
    map_watch_scratch_lock_error, next_harness_failure_streak, next_watch_event_id,
    parse_and_replay_signal_log, parse_common_git_dir, parse_dst_cov_reading,
    parse_dst_failure_line, parse_dst_failure_records, parse_dst_failure_witnesses,
    parse_dst_failure_witnesses_with_tag, parse_dst_failures,
    parse_dst_finished_window_receipt_line, parse_signal_event_params, parse_signal_log_path,
    parse_signal_summary, parse_surviving_mutant_witness,
    parse_surviving_mutant_witness_with_fallback, parse_watch_scratch_dir, parse_watch_working_dir,
    persist_pass_output_artifact, persist_pass_output_artifact_with_io, plan_build_cache_action,
    plan_cycle_passes, plan_round_robin_selection, reader_matches_bounded_bytes,
    rehydrate_commit_states, repair_and_load_signal_log, resolve_absolute_scratch_dir,
    resolve_absolute_scratch_dir_with, resolve_common_git_dir, resolve_default_signal_log_path,
    resolve_signal_log_path, run_git_command_with_program, scratch_dir_key,
    seed_window_for_pass_signal, watch_artifacts_dir, write_artifact_bytes,
    write_artifact_bytes_file, write_signal_line, write_signal_line_file,
};

const OID_1: &str = "0123456789abcdef0123456789abcdef01234567";
const OID_2: &str = "fedcba9876543210fedcba9876543210fedcba98";

struct PropSwapRunner {
    inner: PropWatchRunner,
    swap_path: PathBuf,
    swapped: bool,
}

impl ProcessRunner for PropSwapRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let out = self.inner.run(spec)?;
        if !self.swapped && self.swap_path.is_file() {
            drop(fs::remove_file(&self.swap_path));
            drop(fs::create_dir_all(&self.swap_path));
            self.swapped = true;
        }
        Ok(out)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.inner.run_with_env_policy(spec, env_policy, timeout, budget_ms, cancelled)
    }
}

struct PropWriter(bool);

impl io::Write for PropWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.0 { Err(io::Error::other("w")) } else { Ok(buf.len()) }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum PropStep {
    Output { exit: ProcessExit, stdout: String, stderr: String, create_wt_dir: bool },
    Cancelled,
    TimedOut(CliTimeoutSecs),
    UnconfirmedTimedOut(CliTimeoutSecs),
    IoErr(&'static str),
}

struct PropWatchRunner {
    steps: VecDeque<PropStep>,
    clock: Arc<ManualClock>,
    interrupt_after_cargo: Option<(usize, Arc<AtomicBool>)>,
    cargo_count: usize,
}

impl PropWatchRunner {
    fn new(clock: Arc<ManualClock>) -> Self {
        Self { steps: VecDeque::new(), clock, interrupt_after_cargo: None, cargo_count: 0 }
    }

    fn push_ok(&mut self, stdout: &str) {
        self.steps.push_back(PropStep::Output {
            exit: ProcessExit::SUCCESS,
            stdout: stdout.to_owned(),
            stderr: String::new(),
            create_wt_dir: false,
        });
    }

    fn push_wt_add(&mut self) {
        self.steps.push_back(PropStep::Output {
            exit: ProcessExit::SUCCESS,
            stdout: String::new(),
            stderr: String::new(),
            create_wt_dir: true,
        });
    }

    fn push_fail(&mut self, code: u8, stderr: &str) {
        self.steps.push_back(PropStep::Output {
            exit: ProcessExit::Exited(ExitCode::new(code)),
            stdout: String::new(),
            stderr: stderr.to_owned(),
            create_wt_dir: false,
        });
    }

    fn pop_step(&mut self, spec: &CommandSpec) -> PropStep {
        let step = self.steps.pop_front().unwrap_or(PropStep::Output {
            exit: ProcessExit::SUCCESS,
            stdout: String::new(),
            stderr: String::new(),
            create_wt_dir: false,
        });
        if let PropStep::Output { create_wt_dir: true, .. } = &step
            && let Some(wt_arg) = spec.args.as_slice().get(5)
        {
            drop(fs::create_dir_all(wt_arg));
        }
        step
    }
}

impl ProcessRunner for PropWatchRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        match self.pop_step(spec) {
            PropStep::Output { exit, stdout, stderr, .. } => {
                Ok(ProcessOutput::new(exit, stdout, stderr))
            }
            PropStep::TimedOut(timeout) | PropStep::UnconfirmedTimedOut(timeout) => {
                Err(ProcessError::TimedOut { timeout })
            }
            PropStep::IoErr(msg) => Err(ProcessError::IoFailed(msg.to_owned())),
            PropStep::Cancelled => Err(ProcessError::IoFailed("cancelled".to_owned())),
        }
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.cargo_count = self.cargo_count.saturating_add(1);
        let _ = self.clock.advance_millis(10);
        if let Some((at, ref flag)) = self.interrupt_after_cargo
            && self.cargo_count == at
        {
            flag.store(true, Ordering::Release);
        }
        match self.pop_step(spec) {
            PropStep::Output { exit, stdout, stderr, .. } => {
                Ok(Some(ProcessOutput::new(exit, stdout, stderr)))
            }
            PropStep::Cancelled => Ok(None),
            PropStep::TimedOut(timeout) => {
                Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout }))
            }
            PropStep::UnconfirmedTimedOut(timeout) => {
                struct DummyHandle;
                impl symbiote_adapter_cli::SpawnedProcess for DummyHandle {
                    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                        Ok(None)
                    }
                    fn kill(&mut self) -> Result<(), ProcessError> {
                        Ok(())
                    }
                }
                Err(ProcessFailure::with_unconfirmed_stop(
                    ProcessError::TimedOut { timeout },
                    symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(DummyHandle)),
                ))
            }
            PropStep::IoErr(msg) => {
                Err(ProcessFailure::from_error(ProcessError::IoFailed(msg.to_owned())))
            }
        }
    }
}

fn prop_temp_dir(tag: &str, case: u32) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("symbiote-prop-watch-{tag}-{}-{case}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

fn build_opts(
    scratch: Option<WatchScratchDir>,
    log: Option<SignalLogPath>,
    max_passes: WatchMaxPasses,
    cycle_limit: WatchCycleLimit,
) -> Option<WatchOptions> {
    Some(WatchOptions {
        git_ref: GitRefName::try_new(DEFAULT_WATCH_REF.to_owned()).ok()?,
        repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
        scratch_dir: scratch,
        signal_log_path: log,
        poll_ms: PollIntervalMs::const_new::<DEFAULT_WATCH_POLL_MS>(),
        pass_budget_secs: WatchPassBudgetSecs::const_new::<DEFAULT_WATCH_PASS_BUDGET_SECS>(),
        dst_seeds: SeedCount::const_new::<DEFAULT_WATCH_DST_SEEDS>(),
        max_passes,
        cycle_limit,
        exploration_mode: WatchExplorationMode::SinglePass,
        cov_probe_every: None,
        mutants_probe_every: None,
        max_window_budget_ms: None,
        format: OutputFormat::Json,
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn domain_and_closed_set_invariants_hold(
        raw_passes in 0u8..=6,
        raw_cycles in 0u32..=100_005,
        raw_cadence in 0u16..=10_005,
        raw_window_budget in 0u32..=86_400_005,
        elapsed_ms in 0u64..=10_000,
        completed in 0u32..=4,
        interrupted in any::<bool>(),
        ref_kind in 0u8..7,
        kind_idx in 0usize..4,
        outcome_idx in 0usize..5,
        stop_idx in 0usize..3,
        mode_idx in 0usize..2,
    ) {
        let candidate_ref = match ref_kind {
            0 => "main",
            1 => "refs/heads/feat_1.0",
            2 => "-bad",
            3 => "/bad",
            4 => "bad/",
            5 => "a..b",
            _ => "a//b",
        };
        let check = SafeGitRef::check(candidate_ref);
        if ref_kind <= 1 {
            prop_assert_eq!(check, Ok(()));
            prop_assert!(GitRefName::try_new(candidate_ref.to_owned()).is_ok());
        } else {
            prop_assert_eq!(check, Err(SafeGitRefError));
            prop_assert!(GitRefName::try_new(candidate_ref.to_owned()).is_err());
        }

        let mp_str = WatchMaxPasses::from_str(&raw_passes.to_string());
        prop_assert_eq!(mp_str.is_ok(), (1..=MAX_WATCH_PASSES).contains(&raw_passes));

        let current_ver = WatchLogFormatVersion::CURRENT.as_u8();
        prop_assert!(WatchLogFormatVersion::from_str("abc").is_err());
        for candidate in [raw_passes, current_ver, current_ver + 1] {
            let v_str = WatchLogFormatVersion::from_str(&candidate.to_string());
            prop_assert_eq!(v_str.is_ok(), (1..=current_ver).contains(&candidate));
            let decoded_v = WatchLogFormatVersion::decode_wire(candidate);
            prop_assert_eq!(decoded_v.is_ok(), (1..=current_ver).contains(&candidate));
            if let Ok(v) = decoded_v {
                prop_assert_eq!(v.as_u8(), candidate);
                prop_assert_eq!(v.is_legacy_v1(), candidate == 1);
                prop_assert_eq!(v.to_string(), candidate.to_string());
            } else if let Err(err) = decoded_v {
                prop_assert!(err.to_string().contains("expected `1` or `2`"));
            }
            if let Some(nz) = NonZeroU8::new(candidate) {
                prop_assert_eq!(WatchLogFormatVersion::try_new(nz).is_ok(), candidate <= current_ver);
            }
        }
        drop(
            WatchSignalLogDecodeError::InvalidSeedWindow {
                version: 2,
                detail: "bad".to_owned(),
            }
            .to_string(),
        );
        prop_assert!(WatchMaxPasses::from_str("abc").is_err());
        if let Some(nz) = NonZeroU8::new(raw_passes) {
            let parsed = WatchMaxPasses::try_new(nz);
            if raw_passes <= MAX_WATCH_PASSES {
                if let Ok(mp) = parsed {
                    prop_assert_eq!(mp.as_u8(), raw_passes);
                    prop_assert_eq!(mp.includes_dst(), raw_passes >= 2);
                    prop_assert_eq!(mp.includes_cov_probe(), raw_passes >= 3);
                    prop_assert_eq!(mp.includes_mutants_probe(), raw_passes == 4);
                } else {
                    prop_assert!(false);
                }
            } else {
                prop_assert!(parsed.is_err());
            }
        }

        let mc_str = WatchMaxCycles::from_str(&raw_cycles.to_string());
        prop_assert_eq!(mc_str.is_ok(), (1..=MAX_WATCH_CYCLES).contains(&raw_cycles));
        prop_assert!(WatchMaxCycles::from_str("abc").is_err());
        if let Some(nz) = NonZeroU32::new(raw_cycles) {
            let parsed = WatchMaxCycles::try_new(nz);
            if raw_cycles <= MAX_WATCH_CYCLES {
                if let Ok(mc) = parsed {
                    prop_assert_eq!(mc.as_u32(), raw_cycles);
                } else {
                    prop_assert!(false);
                }
            } else {
                prop_assert!(parsed.is_err());
            }
        }

        let cad_str = WatchProbeCadence::from_str(&raw_cadence.to_string());
        prop_assert_eq!(cad_str.is_ok(), (1..=MAX_WATCH_PROBE_CADENCE).contains(&raw_cadence));
        prop_assert!(WatchProbeCadence::from_str("abc").is_err());
        if let Some(nz) = NonZeroU16::new(raw_cadence) {
            let parsed = WatchProbeCadence::try_new(nz);
            if raw_cadence <= MAX_WATCH_PROBE_CADENCE {
                if let Ok(cad) = parsed {
                    prop_assert_eq!(cad.as_u16(), raw_cadence);
                    prop_assert!(!cad.triggers_on_window(0));
                    prop_assert!(cad.triggers_on_window(u32::from(raw_cadence)));
                    let _ = cad.triggers_on_window(completed);
                } else {
                    prop_assert!(false);
                }
            } else {
                prop_assert!(parsed.is_err());
            }
        }

        let wb_str = WatchWindowBudgetMs::from_str(&raw_window_budget.to_string());
        prop_assert_eq!(
            wb_str.is_ok(),
            (1..=MAX_WATCH_WINDOW_BUDGET_MS).contains(&raw_window_budget)
        );
        prop_assert!(WatchWindowBudgetMs::from_str("abc").is_err());
        if let Some(nz) = NonZeroU32::new(raw_window_budget) {
            let parsed = WatchWindowBudgetMs::try_new(nz);
            if raw_window_budget <= MAX_WATCH_WINDOW_BUDGET_MS {
                if let Ok(wb) = parsed {
                    prop_assert_eq!(wb.as_u32(), raw_window_budget);
                    prop_assert_eq!(wb.as_u64(), u64::from(raw_window_budget));
                    let _ = wb.remaining_ms(elapsed_ms);
                    let _ = wb.effective_pass_budget_ms(
                        elapsed_ms,
                        WatchPassBudgetSecs::const_new::<1>(),
                    );
                } else {
                    prop_assert!(false);
                }
            } else {
                prop_assert!(parsed.is_err());
            }
        }
        // Cover both remaining < pass_ms, remaining >= pass_ms, and remaining == 0 explicitly
        let wb500 = WatchWindowBudgetMs::const_new::<500>();
        let pb1 = WatchPassBudgetSecs::const_new::<1>();
        prop_assert_eq!(wb500.effective_pass_budget_ms(100, pb1), Some(400));
        prop_assert_eq!(wb500.effective_pass_budget_ms(500, pb1), None);
        prop_assert_eq!(WatchWindowBudgetMs::const_new::<2_000>().effective_pass_budget_ms(0, pb1), Some(1_000));

        let _ = WatchExplorationMode::default();
        let emode = WatchExplorationMode::members()[mode_idx];
        prop_assert_eq!(WatchExplorationMode::from_str(emode.as_str()), Ok(emode));
        prop_assert_eq!(emode.is_continuous(), emode == WatchExplorationMode::Continuous);

        let kind = WatchPassKind::members()[kind_idx];
        prop_assert_eq!(WatchPassKind::from_str(kind.as_str()), Ok(kind));
        prop_assert!(kind.authorizes_observed());
        let _ = (kind.signal_source(), kind.work_stratum(), kind.prevention_layer());

        let outcome = WatchPassOutcome::members()[outcome_idx];
        prop_assert_eq!(WatchPassOutcome::from_str(outcome.as_str()), Ok(outcome));
        prop_assert_eq!(outcome.emits_signal(), outcome != WatchPassOutcome::Preempted);
        prop_assert_eq!(outcome.is_passed(), outcome == WatchPassOutcome::Passed);
        prop_assert_eq!(
            outcome.is_failure(),
            matches!(outcome, WatchPassOutcome::OracleFailed | WatchPassOutcome::HarnessFailed)
        );
        prop_assert_eq!(
            outcome.advances_seed_cursor(),
            matches!(outcome, WatchPassOutcome::Passed | WatchPassOutcome::OracleFailed)
        );
        let streak = raw_passes.min(MAX_CONSECUTIVE_HARNESS_FAILURES + 1);
        prop_assert_eq!(
            allows_harness_retry(streak),
            streak < MAX_CONSECUTIVE_HARNESS_FAILURES
        );
        let next_streak = next_harness_failure_streak(streak, outcome);
        match outcome {
            WatchPassOutcome::Passed | WatchPassOutcome::OracleFailed => prop_assert_eq!(next_streak, 0),
            WatchPassOutcome::HarnessFailed => prop_assert_eq!(
                next_streak,
                if streak < MAX_CONSECUTIVE_HARNESS_FAILURES {
                    streak + 1
                } else {
                    MAX_CONSECUTIVE_HARNESS_FAILURES
                }
            ),
            WatchPassOutcome::TimedOut | WatchPassOutcome::Preempted => {
                prop_assert_eq!(next_streak, streak);
            }
        }

        let stop = WatchStopReason::members()[stop_idx];
        prop_assert_eq!(WatchStopReason::from_str(stop.as_str()), Ok(stop));

        let _ = WatchCycleLimit::default();
        prop_assert_eq!(WatchCycleLimit::Once.stop_reason_after_cycle(0, false), None);
        let once_stop = WatchCycleLimit::Once.stop_reason_after_cycle(completed, interrupted);
        if interrupted {
            prop_assert_eq!(once_stop, Some(WatchStopReason::Interrupted));
        } else if completed >= 1 {
            prop_assert_eq!(once_stop, Some(WatchStopReason::CompletedOnce));
        } else {
            prop_assert_eq!(once_stop, None);
        }

        let bounded = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<2>());
        let b_stop = bounded.stop_reason_after_cycle(completed, interrupted);
        if interrupted {
            prop_assert_eq!(b_stop, Some(WatchStopReason::Interrupted));
        } else if completed >= 2 {
            prop_assert_eq!(b_stop, Some(WatchStopReason::MaxCyclesReached));
        } else {
            prop_assert_eq!(b_stop, None);
        }

        let cont = WatchCycleLimit::UntilInterrupted.stop_reason_after_cycle(completed, interrupted);
        prop_assert_eq!(cont, interrupted.then_some(WatchStopReason::Interrupted));
    }

    #[test]
    fn helpers_and_signal_log_replay_enforce_fail_closed_contracts(
        valid in any::<bool>(),
        err_kind in 0u8..4,
        fail_write in any::<bool>(),
        case_id in 0u32..500,
    ) {
        let dir = prop_temp_dir("helpers", case_id);
        let clock = Arc::new(ManualClock::new());
        let mut runner = PropWatchRunner::new(Arc::clone(&clock));
        if let Ok(repo) = WatchRepoPath::try_new(".".to_owned()) {
            prop_assert!(
                run_git_command_with_program(
                    &mut runner,
                    "",
                    &repo,
                    vec![],
                    CliTimeoutSecs::const_new::<5>(),
                )
                .is_err()
            );
        }

        if valid {
            prop_assert!(parse_watch_working_dir("/tmp/w".to_owned()).is_ok());
            prop_assert!(build_watch_command_spec("git", vec!["status".to_owned()], Some("/tmp/w")).is_ok());
            prop_assert!(build_watch_command_spec("git", vec![], None).is_ok());
            prop_assert!(parse_signal_summary("ok summary".to_owned()).is_ok());
            prop_assert!(parse_watch_scratch_dir("/tmp/s".to_owned()).is_ok());
            prop_assert!(parse_common_git_dir("/tmp/repo/.git".to_owned()).is_ok());
            prop_assert!(parse_signal_log_path("/tmp/l.jsonl".to_owned()).is_ok());
            prop_assert!(next_watch_event_id(1).is_ok());
            if let (Ok(repo), Ok(explicit)) = (
                WatchRepoPath::try_new("/tmp/repo".to_owned()),
                SignalLogPath::try_new("/tmp/explicit.jsonl".to_owned()),
            ) {
                let t30 = CliTimeoutSecs::const_new::<DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS>();
                runner.push_ok(".git\n");
                prop_assert!(resolve_common_git_dir(&mut runner, &repo, t30).is_ok());
                runner.push_ok("/shared/.git\n");
                prop_assert!(resolve_default_signal_log_path(&mut runner, &repo, t30).is_ok());
                prop_assert_eq!(
                    resolve_signal_log_path(Some(&explicit), &mut runner, &repo, t30).ok(),
                    Some(explicit)
                );
                runner.push_ok(".git\n");
                prop_assert!(resolve_signal_log_path(None, &mut runner, &repo, t30).is_ok());
            }
        } else {
            prop_assert!(parse_watch_working_dir(String::new()).is_err());
            prop_assert!(build_watch_command_spec("", vec![], None).is_err());
            prop_assert!(build_watch_command_spec("git", vec!["x".to_owned(); 200], None).is_err());
            prop_assert!(build_watch_command_spec("git", vec![], Some("")).is_err());
            prop_assert!(parse_signal_summary(String::new()).is_err());
            prop_assert!(parse_watch_scratch_dir(String::new()).is_err());
            prop_assert!(parse_common_git_dir(String::new()).is_err());
            prop_assert!(parse_signal_log_path(String::new()).is_err());
            prop_assert!(next_watch_event_id(i64::MAX as u64).is_err());
            if let Ok(repo) = WatchRepoPath::try_new("/tmp/repo".to_owned()) {
                let t30 = CliTimeoutSecs::const_new::<DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS>();
                runner.push_ok("  \n");
                prop_assert!(resolve_common_git_dir(&mut runner, &repo, t30).is_err());
                runner.push_fail(128, "not a repo");
                prop_assert!(resolve_default_signal_log_path(&mut runner, &repo, t30).is_err());
                runner.push_fail(128, "not a repo");
                prop_assert!(resolve_signal_log_path(None, &mut runner, &repo, t30).is_err());
            }
            if let Ok(long_repo) = WatchRepoPath::try_new("r".repeat(4095)) {
                let t30 = CliTimeoutSecs::const_new::<DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS>();
                runner.push_ok(".git\n");
                prop_assert!(resolve_common_git_dir(&mut runner, &long_repo, t30).is_err());
            }
            if let Ok(long_common) = CommonGitDir::try_new("g".repeat(4090)) {
                prop_assert!(default_signal_log_path(&long_common).is_err());
            }
        }

        if let (Ok(e1), Ok(oid), Ok(summary)) = (
            EventId::try_new(WATCH_PRODUCER_ID, 1),
            GitOid::try_new(OID_1),
            SignalSummary::try_new("prop obs".to_owned()),
        ) {
            prop_assert!(build_causal_parents(vec![e1]).is_ok());
            prop_assert!(build_causal_parents(vec![e1, e1]).is_err());

            let emit_path = dir.join("emit.jsonl");
            let mut max_seq = i64::MAX as u64;
            prop_assert!(emit_signal_record_from_parts(&emit_path, &mut max_seq, &oid, WatchPassKind::StaticVerify, ClaimStatus::Observed, "ok".to_owned(), vec![], vec![], None, None, None).is_err());
            let mut s0 = 0u64;
            prop_assert!(emit_signal_record_from_parts(&emit_path, &mut s0, &oid, WatchPassKind::StaticVerify, ClaimStatus::Observed, String::new(), vec![], vec![], None, None, None).is_err());
            prop_assert!(emit_signal_record_from_parts(&emit_path, &mut s0, &oid, WatchPassKind::StaticVerify, ClaimStatus::Observed, "ok".to_owned(), vec![e1, e1], vec![], None, None, None).is_err());
            if let Ok(sim_tag) = RequirementTag::parse(WATCH_DST_FAILURE_TAG) {
                prop_assert!(build_linked_tags(vec![sim_tag.clone()]).is_ok());
                prop_assert!(build_linked_tags(vec![sim_tag.clone(), sim_tag.clone()]).is_err());
                prop_assert!(emit_signal_record_from_parts(&emit_path, &mut s0, &oid, WatchPassKind::StaticVerify, ClaimStatus::Observed, "ok".to_owned(), vec![], vec![sim_tag.clone(), sim_tag], None, None, None).is_err());
            }
            prop_assert!(emit_signal_record_from_parts(&emit_path, &mut s0, &oid, WatchPassKind::StaticVerify, ClaimStatus::Accepted, "ok".to_owned(), vec![], vec![], None, None, None).is_err());
            prop_assert!(emit_signal_record_from_parts(Path::new(""), &mut s0, &oid, WatchPassKind::StaticVerify, ClaimStatus::Observed, "ok".to_owned(), vec![], vec![], None, None, None).is_err());

            let status = if valid { ClaimStatus::Observed } else { ClaimStatus::Accepted };
            let ev = parse_signal_event_params(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L3,
                status,
                commit_oid: oid,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: summary.clone(),
                    target_layer: Some(PreventionLayer::DeterministicTool),
                    witness: None,
                }),
            });
            prop_assert_eq!(ev.is_ok(), valid);
            if let Ok(event) = ev {
                let w_opt = if valid { SeedWindow::try_new(0, SeedCount::const_new::<10>()) } else { None };
                let r_opt = if valid { DstCovReading::try_new(10, 20) } else { None };
                let witness_opt = if valid {
                    MutantSpec::try_new("crates/symbiote-babl/src/lib.rs:1:1: x".to_owned())
                        .ok()
                        .zip(CrateName::try_new("symbiote-babl".to_owned()).ok())
                        .map(|(mutant, target_crate)| ReproWitness::SurvivingMutant {
                            mutant,
                            target_crate,
                            artifact_digest: None,
                        })
                } else {
                    None
                };
                let line = encode_observation_record_json(
                    e1,
                    &event,
                    &summary,
                    PreventionLayer::DeterministicTool,
                    witness_opt.as_ref(),
                    w_opt,
                    r_opt,
                );
                let decoded: Result<SignalLogRecord, _> = serde_json::from_str(&line);
                prop_assert!(decoded.is_ok());
                if let Ok(rec) = decoded {
                    prop_assert!(serde_json::to_string(&rec).is_ok());
                }
                let input = match err_kind {
                    0 => format!("\n{line}\n"),
                    1 => {
                        let mut val = serde_json::from_str::<serde_json::Value>(&line)
                            .unwrap_or(serde_json::Value::Null);
                        val["format_version"] =
                            serde_json::Value::from(WatchLogFormatVersion::CURRENT.as_u8() + 1);
                        val.to_string()
                    }
                    2 => format!("{line}\n{line}\n"),
                    _ => "{invalid json".to_owned(),
                };
                let replayed = parse_and_replay_signal_log(&input);
                prop_assert_eq!(replayed.is_ok(), err_kind == 0);
            }
        }

        // SeedWindow, DstCovReading, parsers, and rehydration
        let count10 = SeedCount::const_new::<10>();
        if let Some(w0) = SeedWindow::try_new(0, count10) {
            prop_assert_eq!(w0.start_seed(), 0);
            prop_assert_eq!(w0.seed_count(), count10);
            prop_assert_eq!(w0.next_seed(), 10);
            if let Ok(s) = serde_json::to_string(&w0) {
                prop_assert!(!s.contains("workflow_seed"));
                prop_assert!(!s.contains("schedule_seed"));
                prop_assert!(!s.contains("fault_seed"));
                prop_assert_eq!(serde_json::from_str::<SeedWindow>(&s).ok(), Some(w0));
                let empty_obj = "{}";
                prop_assert!(serde_json::from_str::<SeedWindow>(empty_obj).is_err());
                let bad_oob = s.replacen("\"start_seed\":0", "\"start_seed\":1000000001", 1);
                prop_assert!(serde_json::from_str::<SeedWindow>(&bad_oob).is_err());
                let bad_next = s.replacen("\"next_seed\":10", "\"next_seed\":11", 1);
                prop_assert!(serde_json::from_str::<SeedWindow>(&bad_next).is_err());
            }
        }
        prop_assert!(SeedWindow::try_new(MAX_SEED_CURSOR + 1, count10).is_none());
        drop(SeedWindowError::StartOutOfBounds { start_seed: 1 }.to_string());
        drop(SeedWindowError::InconsistentNextSeed.to_string());

        if let (Some(r0), Some(r1), Some(r_full)) = (
            DstCovReading::try_new(150, 200),
            DstCovReading::try_new(160, 200),
            DstCovReading::try_new(200, 200),
        ) {
            prop_assert!(r0.is_plateau_after(r0));
            prop_assert!(!r1.is_plateau_after(r0));
            prop_assert!(!r_full.is_plateau_after(r_full));
            if let Ok(s) = serde_json::to_string(&r0) {
                prop_assert_eq!(serde_json::from_str::<DstCovReading>(&s).ok(), Some(r0));
            }
        }
        prop_assert!(DstCovReading::try_new(201, 200).is_none());
        let empty_cov = "{}";
        prop_assert!(serde_json::from_str::<DstCovReading>(empty_cov).is_err());
        let bad_cov_json = r#"{"covered_lines":201,"total_lines":200}"#;
        prop_assert!(serde_json::from_str::<DstCovReading>(bad_cov_json).is_err());
        drop(DstCovReadingError { covered_lines: 201, total_lines: 200 }.to_string());

        prop_assert!(parse_dst_cov_reading("head\nTOTAL 75% (lines: 150/200)").is_some());
        prop_assert!(parse_dst_cov_reading("none").is_none());
        prop_assert!(parse_dst_cov_reading("TOTAL nope").is_none());
        prop_assert!(parse_dst_cov_reading("TOTAL (lines: 1/2").is_none());
        prop_assert!(parse_dst_cov_reading("TOTAL (lines: 1)").is_none());
        prop_assert!(parse_dst_cov_reading("TOTAL (lines: x/2)").is_none());
        prop_assert!(parse_dst_cov_reading("TOTAL (lines: 1/y)").is_none());
        prop_assert!(parse_dst_cov_reading("TOTAL (lines: 3/2)").is_none());

        prop_assert!(parse_surviving_mutant_witness("CAUGHT\nMISSED   \nMISSED crates/symbiote-babl/src/lib.rs:1:1: op", "").is_some());
        prop_assert!(parse_surviving_mutant_witness("", "MISSED apps/symbiote/src/watch.rs:1:1: op").is_some());
        prop_assert!(parse_surviving_mutant_witness("MISSED root.rs:1:1: op", "").is_some());
        prop_assert!(parse_surviving_mutant_witness("MISSED \x07", "").is_none());
        prop_assert!(parse_surviving_mutant_witness("CAUGHT", "").is_none());
        prop_assert!(parse_surviving_mutant_witness_with_fallback("MISSED root.rs:1:1", "", "", None).is_none());
        prop_assert!(extract_mutant_crate_name_with_fallback("crates/symbiote-babl", "").is_some());
        prop_assert!(extract_mutant_crate_name_with_fallback("crates/BAD/src/x.rs", "").is_none());

        let cont_v1 = include_str!("../../../../apps/symbiote/tests/fixtures/watch_continuous_signal_log_v1.jsonl");
        let cont_v2 = include_str!("../../../../apps/symbiote/tests/fixtures/watch_continuous_signal_log_v2.jsonl");
        if let Ok((recs, _)) = parse_and_replay_signal_log(cont_v1) {
            drop(rehydrate_commit_states(&recs));
            let rev: Vec<SignalLogRecord> = recs.into_iter().rev().collect();
            drop(rehydrate_commit_states(&rev));
        }
        prop_assert!(parse_and_replay_signal_log(cont_v2).is_ok());
        prop_assert!(
            parse_and_replay_signal_log(&cont_v1.replacen("\"next_seed\":10", "\"next_seed\":11", 1))
                .is_err()
        );
        prop_assert!(
            parse_and_replay_signal_log(&cont_v2.replacen(
                "\"format_version\":2,\"seed_window\"",
                "\"format_version\":1,\"seed_window\"",
                1
            ))
            .is_err()
        );
        prop_assert!(
            parse_and_replay_signal_log(&cont_v1.replacen(
                "\"format_version\":1,\"seed_window\"",
                "\"format_version\":2,\"seed_window\"",
                1
            ))
            .is_err()
        );

        let mut w = PropWriter(fail_write);
        let write_ok = write_signal_line(&mut w, "{}").is_ok();
        prop_assert_eq!(write_ok, !fail_write);
        let empty_path_err =
            append_signal_line_with_io(Path::new(""), "{}", write_signal_line_file, |_| Ok(()))
                .is_err();
        prop_assert!(empty_path_err);
        let sync_file = dir.join("sync.jsonl");
        let write_fn_err = append_signal_line_with_io(
            &sync_file,
            "{}",
            |_, _| {
                Err(RunnerError::Io {
                    operation: "write",
                    detail: "fail".to_owned(),
                })
            },
            |_| Ok(()),
        )
        .is_err();
        prop_assert!(write_fn_err);
        let sync_err =
            append_signal_line_with_io(&sync_file, "{}", write_signal_line_file, |_| {
                Err(io::Error::other("s"))
            })
            .is_err();
        prop_assert!(sync_err);
        let sync_ok =
            append_signal_line_with_io(&sync_file, "{}", write_signal_line_file, |_| Ok(()))
                .is_ok();
        prop_assert!(sync_ok);
        if let Ok(lf) =
            fs::OpenOptions::new().create(true).read(true).append(true).open(&sync_file)
            && let Ok(held) =
                symbiote_babl_runner::lock_exclusive_file(lf, "hold prop watch lock")
        {
            let locked_err = append_signal_line_with_io(
                &sync_file,
                "{}",
                write_signal_line_file,
                |_| Ok(()),
            )
            .is_err();
            prop_assert!(locked_err);
            drop(held);
        }
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn execute_watch_lifecycle_and_preemption_properties_hold(
        mode in 0u8..6,
        case_id in 0u32..1000,
    ) {
        let dir = prop_temp_dir("life", case_id);
        let scratch = dir.join("scratch");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let interrupt = AtomicBool::new(false);

        let scratch_opt = WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok();
        let common_git = dir.join("common-git");
        let common_out = format!("{}\n", common_git.to_string_lossy());
        let Some(mut opts) = build_opts(
            scratch_opt,
            None,
            WatchMaxPasses::const_new::<2>(),
            WatchCycleLimit::Once,
        ) else {
            prop_assert!(false);
            return Ok(());
        };
        let mut runner = PropWatchRunner::new(Arc::clone(&clock));

        match mode {
            0 => {
                // Startup cleanup + foreign producer record + 2 passes + resume with 1 pass
                drop(fs::create_dir_all(scratch.join(format!("{WATCH_WORKTREE_PREFIX}stale"))));
                drop(fs::create_dir_all(scratch.join(format!("{WATCH_TARGET_PREFIX}stale"))));
                drop(fs::write(scratch.join("other.txt"), "ok"));
                let durable_dir = common_git.join(WATCH_SIGNAL_LOG_DIR_NAME);
                drop(fs::create_dir_all(&durable_dir));
                if let Some(first) = include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl").lines().next() {
                    let foreign = first.replacen("\"producer\":7", "\"producer\":1", 1);
                    drop(fs::write(
                        durable_dir.join(WATCH_SIGNAL_LOG_FILE_NAME),
                        format!("{foreign}\n"),
                    ));
                }
                runner.push_ok(&common_out);
                runner.push_ok("");
                runner.push_ok("");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_ok("ok");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("ok");
                runner.push_ok("");
                runner.push_ok("");
                let rep = execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt);
                prop_assert!(rep.is_ok());
                let mut opts2 = opts.clone();
                opts2.max_passes = WatchMaxPasses::const_new::<1>();
                let mut r2 = PropWatchRunner::new(Arc::clone(&clock));
                r2.push_ok(&common_out);
                r2.push_ok(&format!("{OID_2}\n"));
                r2.push_wt_add();
                r2.push_ok("ok");
                r2.push_ok("");
                r2.push_ok("");
                prop_assert!(execute_watch_with_ports(&opts2, &mut r2, &clock, &temp_id, &drain, &interrupt).is_ok());
            }
            1 => {
                // Default scratch dir + nested log + control-only stderr + preemption + idle wait + timeout
                opts.scratch_dir = None;
                opts.signal_log_path = SignalLogPath::try_new(
                    dir.join("sub").join("sig.jsonl").to_string_lossy().into_owned(),
                )
                .ok();
                opts.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<4>());
                runner.push_ok(&common_out);
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_fail(1, "\x07");
                runner.push_ok(&format!("{OID_2}\n"));
                runner.push_ok("");
                runner.push_ok("");
                runner.push_wt_add();
                runner.push_fail(2, " ");
                runner.push_ok(&format!("{OID_2}\n"));
                runner.steps.push_back(PropStep::TimedOut(CliTimeoutSecs::const_new::<5>()));
                runner.push_ok("");
                runner.push_ok("");
                runner.push_ok(&format!("{OID_2}\n"));
                runner.push_ok(&format!("{OID_2}\n"));
                let rep = execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt);
                prop_assert!(rep.is_ok());
            }
            2 => {
                // UnconfirmedTimedOut + IoErr + stderr detail
                runner.push_ok(&common_out);
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.steps.push_back(PropStep::UnconfirmedTimedOut(CliTimeoutSecs::const_new::<5>()));
                runner.push_ok(&format!("{OID_1}\n"));
                runner.steps.push_back(PropStep::IoErr("io"));
                runner.push_ok("");
                runner.push_ok("");
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_ok());
            }
            3 => {
                // Pre-interrupt, mid-pass cancel, and post-pass-1 interrupt
                interrupt.store(true, Ordering::Release);
                runner.push_ok(&common_out);
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_ok());

                let mut r_c = PropWatchRunner::new(Arc::clone(&clock));
                r_c.push_ok(&common_out);
                r_c.push_ok(&format!("{OID_1}\n"));
                r_c.push_wt_add();
                r_c.steps.push_back(PropStep::Cancelled);
                r_c.push_ok("");
                r_c.push_ok("");
                let f0 = AtomicBool::new(false);
                prop_assert!(execute_watch_with_ports(&opts, &mut r_c, &clock, &temp_id, &drain, &f0).is_ok());

                let flag = Arc::new(AtomicBool::new(false));
                let mut r_p1 = PropWatchRunner::new(Arc::clone(&clock));
                r_p1.interrupt_after_cargo = Some((1, Arc::clone(&flag)));
                r_p1.push_ok(&common_out);
                r_p1.push_ok(&format!("{OID_1}\n"));
                r_p1.push_wt_add();
                r_p1.push_ok("ok");
                r_p1.push_ok("");
                r_p1.push_ok("");
                prop_assert!(execute_watch_with_ports(&opts, &mut r_p1, &clock, &temp_id, &drain, &flag).is_ok());
            }
            4 => {
                // Continuous mode: probes, plateau, surviving mutant, no-missed mutant, unparseable cov, and empty plan
                let mut o_cont = opts.clone();
                o_cont.exploration_mode = WatchExplorationMode::Continuous;
                o_cont.max_passes = WatchMaxPasses::const_new::<4>();
                drop(plan_cycle_passes(&o_cont, &CommitExplorationState::default()));
                let exhausted = CommitExplorationState {
                    next_seed: MAX_SEED_CURSOR + 1,
                    completed_windows: 1,
                    consecutive_harness_failures: 0,
                    last_cov_reading: None,
                    static_verified: true,
                    last_event_id: None,
                };
                drop(plan_cycle_passes(&o_cont, &exhausted));
                let halted = CommitExplorationState {
                    next_seed: 0,
                    completed_windows: 0,
                    consecutive_harness_failures: MAX_CONSECUTIVE_HARNESS_FAILURES,
                    last_cov_reading: None,
                    static_verified: true,
                    last_event_id: None,
                };
                prop_assert!(plan_cycle_passes(&o_cont, &halted).is_empty());
                o_cont.max_passes = WatchMaxPasses::const_new::<2>();
                o_cont.cov_probe_every = Some(WatchProbeCadence::const_new::<1>());
                o_cont.mutants_probe_every = Some(WatchProbeCadence::const_new::<1>());
                o_cont.max_window_budget_ms = Some(WatchWindowBudgetMs::const_new::<500>());
                o_cont.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<4>());
                // Common Git directory discovery + Cycle 1: verify + dst + cov unparseable + mutants fail (no MISSED)
                runner.push_ok(&common_out);
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_ok("verify");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("dst");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("no cov");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_fail(2, "generic");
                // Cycle 2 (reuses OID_1 worktree): dst + cov baseline + mutants MISSED
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("dst");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("TOTAL 75% (lines: 150/200)\n");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.steps.push_back(PropStep::Output {
                    exit: ProcessExit::Exited(ExitCode::new(2)),
                    stdout: "MISSED crates/symbiote-babl/src/lib.rs:1:1: x\n".to_owned(),
                    stderr: String::new(),
                    create_wt_dir: false,
                });
                // Cycle 3 (reuses OID_1 worktree): dst + cov improving (160/200) + mutants pass
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("dst");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("TOTAL 80% (lines: 160/200)\n");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("caught");
                // Cycle 4 (reuses OID_1 worktree): dst + cov plateau (160/200) + mutants pass + exit cleanup
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("dst");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("TOTAL 80% (lines: 160/200)\n");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("caught");
                runner.push_ok("");
                runner.push_ok("");
                prop_assert!(execute_watch_with_ports(&o_cont, &mut runner, &clock, &temp_id, &drain, &interrupt).is_ok());

                // Continuous with max_passes=1 -> empty planned pass list on cycle 2 clears OID_1
                let mut o_idle = opts.clone();
                o_idle.exploration_mode = WatchExplorationMode::Continuous;
                o_idle.max_passes = WatchMaxPasses::const_new::<1>();
                o_idle.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<2>());
                o_idle.signal_log_path = SignalLogPath::try_new(
                    dir.join("idle.jsonl").to_string_lossy().into_owned(),
                )
                .ok();
                let mut r_idle = PropWatchRunner::new(Arc::clone(&clock));
                r_idle.push_ok(&format!("{OID_1}\n"));
                r_idle.push_wt_add();
                r_idle.push_ok("verify");
                r_idle.push_ok(&format!("{OID_1}\n"));
                r_idle.push_ok("");
                r_idle.push_ok("");
                prop_assert!(execute_watch_with_ports(&o_idle, &mut r_idle, &clock, &temp_id, &drain, &interrupt).is_ok());

                // Continuous commit change replaces OID_1 with OID_2
                let mut o_switch = opts;
                o_switch.exploration_mode = WatchExplorationMode::Continuous;
                o_switch.max_passes = WatchMaxPasses::const_new::<2>();
                o_switch.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<2>());
                o_switch.signal_log_path = SignalLogPath::try_new(
                    dir.join("switch.jsonl").to_string_lossy().into_owned(),
                )
                .ok();
                let mut r_switch = PropWatchRunner::new(Arc::clone(&clock));
                r_switch.push_ok(&format!("{OID_1}\n"));
                r_switch.push_wt_add();
                r_switch.push_ok("verify 1");
                r_switch.push_ok(&format!("{OID_1}\n"));
                r_switch.push_ok("dst 1");
                r_switch.push_ok(&format!("{OID_2}\n"));
                r_switch.push_ok("");
                r_switch.push_ok("");
                r_switch.push_wt_add();
                r_switch.push_ok("verify 2");
                r_switch.push_ok(&format!("{OID_2}\n"));
                r_switch.push_ok("dst 2");
                r_switch.push_ok("");
                r_switch.push_ok("");
                prop_assert!(execute_watch_with_ports(&o_switch, &mut r_switch, &clock, &temp_id, &drain, &interrupt).is_ok());
            }
            _ => {
                // Cycle budget exhaustion (both Ok and log write Err on pass 2) + single-pass max_passes=4
                let mut o_b = opts.clone();
                o_b.max_window_budget_ms = Some(WatchWindowBudgetMs::const_new::<5>());
                runner.push_ok(&common_out);
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_ok("verify");
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_ok("");
                runner.push_ok("");
                let res_b =
                    execute_watch_with_ports(&o_b, &mut runner, &clock, &temp_id, &drain, &interrupt);
                prop_assert!(res_b.is_ok());
                if let Ok(rep_b) = res_b {
                    prop_assert_eq!(runner.cargo_count, 1);
                    prop_assert_eq!(rep_b.passes.len(), 2);
                    prop_assert_eq!(rep_b.passes[0].pass, WatchPassKind::StaticVerify);
                    prop_assert_eq!(rep_b.passes[0].outcome, WatchPassOutcome::Passed);
                    prop_assert_eq!(rep_b.passes[1].pass, WatchPassKind::DstSweep);
                    prop_assert_eq!(rep_b.passes[1].outcome, WatchPassOutcome::TimedOut);
                    prop_assert_eq!(rep_b.passes[1].elapsed_ms, 0);
                }

                let swap_log = dir.join("swap.jsonl");
                let mut o_sw = opts;
                o_sw.max_window_budget_ms = Some(WatchWindowBudgetMs::const_new::<5>());
                o_sw.signal_log_path = SignalLogPath::try_new(swap_log.to_string_lossy().into_owned()).ok();
                let mut r_in = PropWatchRunner::new(Arc::clone(&clock));
                r_in.push_ok(&format!("{OID_1}\n"));
                r_in.push_wt_add();
                r_in.push_ok("verify");
                r_in.push_ok(&format!("{OID_1}\n"));
                r_in.push_ok("");
                r_in.push_ok("");
                let mut r_sw = PropSwapRunner { inner: r_in, swap_path: swap_log, swapped: false };
                prop_assert!(execute_watch_with_ports(&o_sw, &mut r_sw, &clock, &temp_id, &drain, &interrupt).is_err());
                prop_assert_eq!(r_sw.inner.cargo_count, 1);
            }
        }
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn execute_watch_error_paths_fail_closed(
        err_mode in 0u8..4,
        case_id in 0u32..1000,
    ) {
        let dir = prop_temp_dir("err", case_id);
        let scratch = dir.join("scratch");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let interrupt = AtomicBool::new(false);
        let blocker = dir.join("blocker");
        drop(fs::write(&blocker, "f"));

        let scratch_opt = WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok();
        let common_git = dir.join("common-git");
        let common_out = format!("{}\n", common_git.to_string_lossy());
        let Some(opts) = build_opts(
            scratch_opt,
            None,
            WatchMaxPasses::const_new::<2>(),
            WatchCycleLimit::Once,
        ) else {
            prop_assert!(false);
            return Ok(());
        };
        let mut runner = PropWatchRunner::new(Arc::clone(&clock));

        match err_mode {
            0 => {
                // Invalid cargo_bin, bad temp_id scratch, bad common git dir, and load_signal_log dir error
                prop_assert!(execute_watch_dyn_with_cargo(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt, "").is_err());
                let mut o_none = opts.clone();
                o_none.scratch_dir = None;
                let bad_temp = ManualTempIdPort::new(PathBuf::from("a\nb"), NonZeroU32::MIN);
                runner.push_ok(".git\n");
                prop_assert!(execute_watch_with_ports(&o_none, &mut runner, &clock, &bad_temp, &drain, &interrupt).is_err());
                runner.push_ok("  \n");
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
                prop_assert!(load_signal_log(&dir).is_err());
                let mut o_dir_log = opts;
                o_dir_log.signal_log_path =
                    SignalLogPath::try_new(dir.to_string_lossy().into_owned()).ok();
                prop_assert!(
                    execute_watch_with_ports(
                        &o_dir_log, &mut runner, &clock, &temp_id, &drain, &interrupt
                    )
                    .is_err()
                );
            }
            1 => {
                // File scratch_dir (read_dir err) and sub-file scratch_dir (create_dir_all err)
                let ok_log = SignalLogPath::try_new(dir.join("l.jsonl").to_string_lossy().into_owned()).ok();
                let mut o1 = opts.clone();
                o1.scratch_dir = WatchScratchDir::try_new(blocker.to_string_lossy().into_owned()).ok();
                o1.signal_log_path = ok_log.clone();
                prop_assert!(execute_watch_with_ports(&o1, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
                let mut o2 = opts;
                o2.scratch_dir = WatchScratchDir::try_new(blocker.join("sub").to_string_lossy().into_owned()).ok();
                o2.signal_log_path = ok_log;
                prop_assert!(execute_watch_with_ports(&o2, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
            }
            2 => {
                // Git rev-parse io err, non-zero exit, bad oid, worktree add fail, mid-cycle rev-parse fail
                runner.push_ok(&common_out);
                runner.steps.push_back(PropStep::IoErr("git"));
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
                runner.push_ok(&common_out);
                runner.push_fail(128, "ref");
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
                runner.push_ok(&common_out);
                runner.push_ok("bad");
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
                runner.push_ok(&common_out);
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_fail(128, "wt");
                runner.push_ok("");
                runner.push_ok("");
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
                runner.push_ok(&common_out);
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_ok("ok");
                runner.push_fail(128, "mid");
                runner.push_ok("");
                runner.push_ok("");
                prop_assert!(execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt).is_err());
            }
            _ => {
                // pin_detached_worktree target file blocker + oversized paths + append_signal_record parent blocker
                drop(fs::create_dir_all(&scratch));
                if let (Ok(repo), Ok(oid)) = (WatchRepoPath::try_new(".".to_owned()), GitOid::try_new(OID_1)) {
                    let pt = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
                    let target_file = scratch.join(format!("{WATCH_TARGET_PREFIX}{}-1-1", &OID_1[..12]));
                    drop(fs::write(&target_file, "x"));
                    prop_assert!(symbiote_babl_runner::watch::pin_detached_worktree(&mut runner, &repo, &scratch, &oid, &pt, CliTimeoutSecs::const_new::<5>()).is_err());
                    drop(fs::remove_file(&target_file));
                    prop_assert!(symbiote_babl_runner::watch::pin_detached_worktree(&mut runner, &repo, &PathBuf::from("a".repeat(4070)), &oid, &pt, CliTimeoutSecs::const_new::<5>()).is_err());
                    prop_assert!(symbiote_babl_runner::watch::pin_detached_worktree(&mut runner, &repo, &PathBuf::from("a".repeat(4060)), &oid, &pt, CliTimeoutSecs::const_new::<5>()).is_err());
                }
                let swap_mid = dir.join("mid-pass-swap.jsonl");
                drop(fs::write(&swap_mid, ""));
                let mut o_log = opts.clone();
                o_log.signal_log_path = SignalLogPath::try_new(swap_mid.to_string_lossy().into_owned()).ok();
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_ok("ok");
                runner.push_ok("");
                runner.push_ok("");
                let mut r_mid_swap = PropSwapRunner { inner: runner, swap_path: swap_mid, swapped: false };
                prop_assert!(execute_watch_with_ports(&o_log, &mut r_mid_swap, &clock, &temp_id, &drain, &interrupt).is_err());
                // Failed pass artifact persistence failure when artifacts path is a regular file.
                let art_parent = dir.join("art-blocked");
                drop(fs::create_dir_all(&art_parent));
                drop(fs::write(art_parent.join(WATCH_ARTIFACTS_DIR_NAME), "not a dir"));
                let mut o_art = opts;
                o_art.signal_log_path = SignalLogPath::try_new(art_parent.join("s.jsonl").to_string_lossy().into_owned()).ok();
                let mut r_art = PropWatchRunner::new(Arc::clone(&clock));
                r_art.push_ok(&format!("{OID_1}\n"));
                r_art.push_wt_add();
                r_art.push_fail(1, "verify fail");
                r_art.push_ok("");
                r_art.push_ok("");
                prop_assert!(execute_watch_with_ports(&o_art, &mut r_art, &clock, &temp_id, &drain, &interrupt).is_err());
            }
        }
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn dst_failure_witness_parsing_encoding_and_artifacts_hold(
        seed in 0u64..1_000,
        window_seeds in 1u32..100,
        trials in 1u8..=16,
        repeats in any::<bool>(),
        case_id in 0u32..500,
    ) {
        let dir = prop_temp_dir("dst-witness", case_id);
        let Some(oid) = GitOid::try_new(OID_1).ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(e1) = EventId::try_new(WATCH_PRODUCER_ID, 1).ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(sim_tag) = RequirementTag::parse(WATCH_DST_FAILURE_TAG).ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(crate_name) = CrateName::try_new("symbiote-sim".to_owned()).ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(digest) = ArtifactDigest::sha256_from_bytes(b"prop pass output").ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(summary) = SignalSummary::try_new("prop dst witness".to_owned()).ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(mutant) = MutantSpec::try_new("crates/symbiote-sim/src/lib.rs:1:1: op".to_owned()).ok() else {
            prop_assert!(false);
            return Ok(());
        };
        let Some(rule_id) = RuleId::try_new("R-PROP-01".to_owned()).ok() else {
            prop_assert!(false);
            return Ok(());
        };

        // Exhaustive witness encoding across all 4 variants + affected_crates + linked_tags.
        let all_witnesses = [
            ReproWitness::DstSeed { seed, scenario: sim_tag.clone(), artifact_digest: None },
            ReproWitness::DstSeed { seed, scenario: sim_tag.clone(), artifact_digest: Some(digest.clone()) },
            ReproWitness::SurvivingMutant { mutant: mutant.clone(), target_crate: crate_name.clone(), artifact_digest: None },
            ReproWitness::SurvivingMutant { mutant, target_crate: crate_name.clone(), artifact_digest: Some(digest.clone()) },
            ReproWitness::HistoricalBacktest {
                fix_commit: oid.clone(),
                pre_fix_caught: repeats,
                post_fix_false_positives: u32::from(trials),
                detector_rule: rule_id,
            },
            ReproWitness::ArtifactEvidence { digest: digest.clone() },
        ];
        for w in &all_witnesses {
            let encoded_w = encode_repro_witness_json(w);
            let decoded_w = serde_json::from_value::<ReproWitness>(encoded_w).ok();
            prop_assert_eq!(decoded_w.as_ref(), Some(w));
            if let (Ok(crates), Ok(tags)) = (
                AffectedCrates::try_new(vec![crate_name.clone()]),
                LinkedTags::try_new(vec![sim_tag.clone()]),
            ) && let Ok(ev) = parse_signal_event_params(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::DstSweep,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid.clone(),
                affected_crates: crates,
                linked_tags: tags,
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: summary.clone(),
                    target_layer: Some(PreventionLayer::Evaluation),
                    witness: Some(w.clone()),
                }),
            }) {
                let line = encode_observation_record_json(
                    e1,
                    &ev,
                    &summary,
                    PreventionLayer::Evaluation,
                    Some(w),
                    None,
                    None,
                );
                let replayed = parse_and_replay_signal_log(&line);
                prop_assert!(replayed.is_ok());
            }
        }

        // Single-seed & whole-window parsing + formatting + malformed rejection + dedup + cap.
        let single_line = format!(
            "DST-FAILURE track=power_loss seed={seed} trials={trials} repeats={repeats} \
             replay=\"cargo xtask dst --start-seed {seed} --seeds 1\" error=Oracle"
        );
        let window_line = format!(
            "DST-FAILURE track=continuous_sweep start_seed={seed} seeds={window_seeds} trials={trials} \
             replay=\"cargo xtask dst --start-seed {seed} --seeds {window_seeds}\" error=MinFaults"
        );
        let parsed_single = parse_dst_failure_line(&single_line);
        prop_assert!(parsed_single.is_some());
        if let Some(ref f) = parsed_single {
            prop_assert_eq!(f.seed(), seed);
            prop_assert_eq!(f.scope, DstFailureScope::SingleSeed { seed, repeats });
            prop_assert!(f.format_summary_detail(None).contains("seed="));
            prop_assert!(f.format_summary_detail(Some(&digest)).contains(digest.as_str()));
            prop_assert!(f.to_repro_witness(Some(digest.clone())).is_some());
            prop_assert!(f.to_repro_witness_with_tag("bad", None).is_none());
        }
        let parsed_window = parse_dst_failure_line(&window_line);
        prop_assert!(parsed_window.is_some());
        if let Some(ref f) = parsed_window {
            prop_assert_eq!(f.seed(), seed);
            prop_assert!(f.format_summary_detail(Some(&digest)).contains("start_seed="));
        }

        for bad in [
            "Compiling",
            "DST-FAILURE track=t seed=1 trials=1 repeats=true error=E",
            "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"open error=E",
            "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\" \" error=E",
            "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\x07\" error=E",
            "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\" nope",
            "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\" error=\x07",
            "DST-FAILURE bad seed=1 trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track= seed=1 trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track=t\x07 seed=1 trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track=t seed=x trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track=t start_seed=x seeds=1 trials=1 replay=\"x\" error=E",
            "DST-FAILURE track=t start_seed=1 seeds=0 trials=1 replay=\"x\" error=E",
            "DST-FAILURE track=t seed=1 trials=0 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track=t seed=1 trials=1 repeats=x replay=\"x\" error=E",
            "DST-FAILURE track=t k=v seed=1 trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track=t seed=1 start_seed=1 seeds=1 trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE seed=1 trials=1 repeats=true replay=\"x\" error=E",
            "DST-FAILURE track=t seed=1 repeats=true replay=\"x\" error=E",
        ] {
            prop_assert_eq!(parse_dst_failure_line(bad), None);
        }

        let both_lines = format!("{single_line}\n{window_line}\n");
        prop_assert_eq!(parse_dst_failure_records(&both_lines, &single_line).len(), 2);
        prop_assert_eq!(parse_dst_failure_witnesses(&both_lines, &single_line).len(), 2);
        prop_assert!(parse_dst_failure_witnesses_with_tag(&both_lines, "", "bad", None).is_empty());

        let mut many = String::new();
        for s in 0..=(MAX_PARSED_DST_FAILURES + 2) {
            let line = format!(
                "DST-FAILURE track=t seed={s} trials=1 repeats=true replay=\"c {s}\" error=E\n"
            );
            many.push_str(&line);
        }
        prop_assert_eq!(parse_dst_failure_records(&many, "").len(), MAX_PARSED_DST_FAILURES);

        // Bounding, artifact persistence, summary clamping, and pure artifact collection.
        prop_assert_eq!(bounded_output_split_budgets(10, 20), None);
        prop_assert!(bounded_output_split_budgets(100, 20).is_some());
        prop_assert_eq!(
            watch_artifacts_dir(Path::new("signals.jsonl")),
            PathBuf::from(".").join(WATCH_ARTIFACTS_DIR_NAME)
        );
        let log_file = dir.join("signals.jsonl");
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let out_both = format_bounded_pass_output(
            WatchPassKind::DstSweep,
            &oid,
            "o",
            "e",
            Some("d"),
            MAX_WATCH_PASS_OUTPUT_BYTES,
        );
        drop(format_bounded_pass_output(WatchPassKind::StaticVerify, &oid, "", "", Some("d"), 256));
        drop(format_bounded_pass_output(WatchPassKind::StaticVerify, &oid, "", "", None, 256));
        let truncated = format_bounded_pass_output(
            WatchPassKind::DstSweep,
            &oid,
            "",
            &"x".repeat(400),
            None,
            128,
        );
        prop_assert!(truncated.len() <= 128);
        let tiny = format_bounded_pass_output(WatchPassKind::DstSweep, &oid, "", "abcdef", None, 8);
        prop_assert!(tiny.len() <= 8);

        let stored = persist_pass_output_artifact(&log_file, &temp_id, &out_both);
        prop_assert!(stored.is_ok());
        if let Ok(d) = stored {
            prop_assert_eq!(persist_pass_output_artifact(&log_file, &temp_id, &out_both).ok(), Some(d.clone()));
            let ro = FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file));
            prop_assert_eq!(ro.get(&d), ArtifactLookup::Available(out_both));
        }
        let blocker = dir.join("blocker");
        drop(fs::write(&blocker, "f"));
        prop_assert!(persist_pass_output_artifact(&blocker.join("s.jsonl"), &temp_id, b"x").is_err());
        let too_big = vec![b'a'; MAX_WATCH_PASS_OUTPUT_BYTES + 1];
        prop_assert!(persist_pass_output_artifact(&log_file, &temp_id, &too_big).is_err());

        let mut ok_aw = PropWriter(false);
        prop_assert!(write_artifact_bytes(&mut ok_aw, b"ok").is_ok());
        let mut bad_aw = PropWriter(true);
        prop_assert!(write_artifact_bytes(&mut bad_aw, b"ok").is_err());
        prop_assert!(
            persist_pass_output_artifact_with_io(
                &log_file,
                &temp_id,
                b"dig",
                MAX_WATCH_PASS_OUTPUT_BYTES,
                |_| Err(ArtifactDigestError::InvalidHex),
                write_artifact_bytes_file,
                |_| Ok(()),
            )
            .is_err()
        );
        if let Some(id_col) = NonZeroU32::new(777)
            && let Ok(d_col) = ArtifactDigest::sha256_from_bytes(b"col")
        {
            let pt_col = ManualTempIdPort::new(dir.clone(), id_col);
            let tmp = watch_artifacts_dir(&log_file)
                .join(format!(".{}-777-1.tmp", d_col.storage_file_name()));
            drop(fs::write(&tmp, "exists"));
            prop_assert!(persist_pass_output_artifact(&log_file, &pt_col, b"col").is_err());
            prop_assert_eq!(fs::read_to_string(&tmp).ok(), Some("exists".to_owned()));
        }
        let wf_err = persist_pass_output_artifact_with_io(
            &log_file,
            &temp_id,
            b"wf",
            MAX_WATCH_PASS_OUTPUT_BYTES,
            ArtifactDigest::sha256_from_bytes,
            |_, _| Err(RunnerError::Io { operation: "w", detail: "fail".to_owned() }),
            |_| Ok(()),
        )
        .is_err();
        prop_assert!(wf_err);
        prop_assert!(
            persist_pass_output_artifact_with_io(
                &log_file,
                &temp_id,
                b"sf",
                MAX_WATCH_PASS_OUTPUT_BYTES,
                ArtifactDigest::sha256_from_bytes,
                write_artifact_bytes_file,
                |_| Err(io::Error::other("s")),
            )
            .is_err()
        );
        if let Ok(d_ren) = ArtifactDigest::sha256_from_bytes(b"ren") {
            drop(fs::create_dir_all(watch_artifacts_dir(&log_file).join(d_ren.storage_file_name())));
            prop_assert!(persist_pass_output_artifact(&log_file, &temp_id, b"ren").is_err());
        }

        let s_none = format_pass_summary(WatchPassKind::StaticVerify, WatchPassOutcome::Passed, &oid, None);
        let s_ctrl = format_pass_summary(WatchPassKind::StaticVerify, WatchPassOutcome::HarnessFailed, &oid, Some("\x07"));
        prop_assert_eq!(s_none.as_str().replace("passed", "harness_failed"), s_ctrl.as_str());
        let long_sum = format_pass_summary(
            WatchPassKind::DstSweep,
            WatchPassOutcome::OracleFailed,
            &oid,
            Some(&"a".repeat(600)),
        );
        prop_assert!(long_sum.as_str().len() <= MAX_SIGNAL_SUMMARY_BYTES);
        let unicode_sum = format_pass_summary(
            WatchPassKind::DstSweep,
            WatchPassOutcome::OracleFailed,
            &oid,
            Some(&format!("╭─ café 😀 {} ─╯", "─".repeat(80))),
        );
        prop_assert!(unicode_sum.as_str().len() <= MAX_SIGNAL_SUMMARY_BYTES);
        prop_assert!(unicode_sum.as_str().bytes().all(|b| (0x20..=0x7E).contains(&b)));
        if let Some(open) = unicode_sum.as_str().rfind("\\u{") {
            let has_close = unicode_sum.as_str()[open..].contains('}');
            prop_assert!(has_close);
        }

        let st = CommitExplorationState::default();
        drop(collect_pass_artifacts_with_tag(
            WatchPassKind::DstSweep,
            WatchPassOutcome::OracleFailed,
            None,
            "",
            &single_line,
            None,
            Some(&digest),
            "invalid",
            &st,
        ));
        drop(collect_pass_artifacts_with_tag(
            WatchPassKind::DstSweep,
            WatchPassOutcome::HarnessFailed,
            None,
            "",
            "no markers",
            None,
            None,
            WATCH_DST_FAILURE_TAG,
            &st,
        ));

        // Finished-window receipt parser & non-zero outcome classifier
        let receipt_line = format!(
            "dst: all 32 seed-window tracks finished start_seed={seed} seeds={window_seeds} trials={trials} (failed: power_loss)"
        );
        prop_assert!(parse_dst_finished_window_receipt_line(&receipt_line).is_some());
        for bad in [
            "dst: incomplete start_seed=0 seeds=1 trials=1",
            "dst: all 32 seed-window tracks passed start_seed=0 seeds=1 trials=1",
            "dst: all 0 seed-window tracks finished start_seed=0 seeds=1 trials=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 trials=1",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 trials=1 (failed: a",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 trials=1 (failed: )",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 trials=1 (failed: a\x07)",
            "dst: all 32 seed-window tracks finished (failed: a)",
            "dst: all 32 seed-window tracks finished  (failed: a)",
            "dst: all 32 seed-window tracks finished bad=0 seeds=1 trials=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=x seeds=1 trials=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 bad=1 trials=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=0 trials=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 bad=1 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 trials=0 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=0 seeds=1 trials=1 extra (failed: a)",
        ] {
            prop_assert_eq!(parse_dst_finished_window_receipt_line(bad), None);
        }
        if let Some(nz_seeds) = NonZeroU32::new(window_seeds)
            && let Ok(sc) = SeedCount::try_new(nz_seeds)
            && let Some(win) = SeedWindow::try_new(seed, sc)
        {
            prop_assert!(has_dst_finished_window_receipt(&receipt_line, "", win));
            prop_assert!(has_dst_finished_window_receipt("", &receipt_line, win));
            if let Some(other_start) = SeedWindow::try_new(seed + 1, sc) {
                prop_assert!(!has_dst_finished_window_receipt(&receipt_line, "", other_start));
            }
            if let Some(other_count) = SeedWindow::try_new(seed, SeedCount::const_new::<101>()) {
                prop_assert!(!has_dst_finished_window_receipt(&receipt_line, "", other_count));
            }
            prop_assert!(!has_dst_finished_window_receipt("none", "", win));
            prop_assert_eq!(
                classify_nonzero_pass_outcome(WatchPassKind::DstSweep, Some(win), &receipt_line, &single_line),
                WatchPassOutcome::OracleFailed
            );
            prop_assert_eq!(
                classify_nonzero_pass_outcome(WatchPassKind::DstSweep, Some(win), &receipt_line, ""),
                WatchPassOutcome::HarnessFailed
            );
            prop_assert_eq!(
                classify_nonzero_pass_outcome(WatchPassKind::DstSweep, Some(win), "", &single_line),
                WatchPassOutcome::HarnessFailed
            );
            prop_assert_eq!(
                classify_nonzero_pass_outcome(WatchPassKind::DstSweep, None, &receipt_line, &single_line),
                WatchPassOutcome::HarnessFailed
            );
        }
        prop_assert_eq!(
            classify_nonzero_pass_outcome(
                WatchPassKind::DstMutantsProbe,
                None,
                "MISSED crates/symbiote-babl/src/lib.rs:1:1: op",
                ""
            ),
            WatchPassOutcome::OracleFailed
        );
        prop_assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstMutantsProbe, None, "", "err"),
            WatchPassOutcome::HarnessFailed
        );
        prop_assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::StaticVerify, None, "", "err"),
            WatchPassOutcome::HarnessFailed
        );
        prop_assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstCovProbe, None, "", "err"),
            WatchPassOutcome::HarnessFailed
        );

        // End-to-end multi-failure DST sweep via execute_watch_with_ports.
        let scratch = dir.join("scratch");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let interrupt = AtomicBool::new(false);
        if let Some(opts) = build_opts(
            WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok(),
            SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok(),
            WatchMaxPasses::const_new::<2>(),
            WatchCycleLimit::Once,
        ) {
            let mut r = PropWatchRunner::new(Arc::clone(&clock));
            r.push_ok(&format!("{OID_1}\n"));
            r.push_wt_add();
            r.push_ok("verify ok");
            r.push_ok(&format!("{OID_1}\n"));
            r.steps.push_back(PropStep::Output {
                exit: ProcessExit::Exited(ExitCode::new(1)),
                stdout: "dst: all 32 seed-window tracks finished start_seed=0 seeds=25 trials=8 (failed: power_loss)\n".to_owned(),
                stderr: both_lines,
                create_wt_dir: false,
            });
            r.push_ok("");
            r.push_ok("");
            let rep = execute_watch_with_ports(&opts, &mut r, &clock, &temp_id, &drain, &interrupt);
            prop_assert!(rep.is_ok());
            if let Ok(report) = rep {
                prop_assert_eq!(report.signals_emitted, 3);
                prop_assert_eq!(report.passes[1].outcome, WatchPassOutcome::OracleFailed);
            }
        }

        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn watch_dst_sweep_scope_and_commit_build_cache_preserve_invariants(
        completed_windows in 0u32..10,
        case_id in 0u32..500,
    ) {
        for &scope in WatchDstSweepScope::members() {
            prop_assert_eq!(WatchDstSweepScope::parse(scope.as_str()), Ok(scope));
        }
        prop_assert!(WatchDstSweepScope::parse("invalid").is_err());
        let expected_scope = if completed_windows == 0 {
            WatchDstSweepScope::FullSuite
        } else {
            WatchDstSweepScope::SeedTracksOnly
        };
        let actual_scope = WatchDstSweepScope::for_completed_windows(completed_windows);
        prop_assert_eq!(actual_scope, expected_scope);
        prop_assert_eq!(actual_scope.uses_seed_tracks_only_flag(), completed_windows > 0);
        prop_assert!(!WatchDstSweepScope::for_completed_windows(0).uses_seed_tracks_only_flag());
        prop_assert!(WatchDstSweepScope::for_completed_windows(1).uses_seed_tracks_only_flag());

        for &action in WatchBuildCacheAction::members() {
            prop_assert_eq!(WatchBuildCacheAction::parse(action.as_str()), Ok(action));
        }
        prop_assert!(WatchBuildCacheAction::parse("invalid").is_err());
        prop_assert_eq!(plan_build_cache_action(None), WatchBuildCacheAction::PinFresh);
        prop_assert_eq!(plan_build_cache_action(Some(true)), WatchBuildCacheAction::Reuse);
        prop_assert_eq!(plan_build_cache_action(Some(false)), WatchBuildCacheAction::Replace);

        let dir = prop_temp_dir("cache", case_id);
        let scratch = dir.join("scratch");
        drop(fs::create_dir_all(&scratch));
        let clock = Arc::new(ManualClock::new());
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let t5 = CliTimeoutSecs::const_new::<5>();
        if let (Ok(repo), Ok(oid1), Ok(oid2)) = (
            WatchRepoPath::try_new(".".to_owned()),
            GitOid::try_new(OID_1),
            GitOid::try_new(OID_2),
        ) {
            let mut runner = PropWatchRunner::new(Arc::clone(&clock));
            let mut cache = CommitBuildCache::empty();
            prop_assert!(!cache.clear(&mut runner, &repo, t5));

            runner.push_wt_add();
            let first = cache
                .ensure_for_commit(&mut runner, &repo, &scratch, &oid1, &temp_id, t5)
                .map(|(p, c)| (p.worktree_path().to_path_buf(), p.target_path().to_path_buf(), c));
            prop_assert!(first.is_ok());

            let reused = cache
                .ensure_for_commit(&mut runner, &repo, &scratch, &oid1, &temp_id, t5)
                .map(|(p, c)| (p.worktree_path().to_path_buf(), p.target_path().to_path_buf(), c));
            prop_assert_eq!(reused, first);

            runner.push_ok("");
            runner.push_ok("");
            runner.push_wt_add();
            let replaced = cache
                .ensure_for_commit(&mut runner, &repo, &scratch, &oid2, &temp_id, t5)
                .map(|(p, c)| (p.worktree_path().to_path_buf(), p.target_path().to_path_buf(), c));
            prop_assert!(replaced.as_ref().is_ok_and(|(_, _, cleaned)| *cleaned));
            prop_assert!(cache.clear(&mut runner, &repo, t5));
            prop_assert!(!cache.clear(&mut runner, &repo, t5));
        }
        drop(fs::remove_dir_all(&dir));
    }
}

mod append_signal_line_with_io {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::io::Write as _;

    use super::*;

    fn prop_partial_write_err(file: &mut fs::File, line: &str) -> Result<(), RunnerError> {
        drop(file.write_all(line.as_bytes()));
        Err(RunnerError::Io {
            operation: "write watch signal log",
            detail: "prop mid-write failure".to_owned(),
        })
    }

    static PROP_SYNC_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn prop_fail_first_sync(_file: &fs::File) -> io::Result<()> {
        if PROP_SYNC_COUNT.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(io::Error::other("prop append sync err"))
        } else {
            Ok(())
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn mixed_commits_and_failed_writes_or_syncs_preserve_exact_on_disk_lines(
            ops in prop::collection::vec(0u8..4, 1..8),
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-append-io", case_id);

            let empty_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                Path::new(""),
                "{}",
                write_signal_line_file,
                |_| Ok(()),
            );
            let is_empty_err = matches!(
                empty_err,
                Err(RunnerError::Io { operation: "open watch signal log", .. })
            );
            prop_assert!(is_empty_err);

            let blocker = dir.join("blocker");
            drop(fs::write(&blocker, b"x"));
            let parent_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &blocker.join("log.jsonl"),
                "{}",
                write_signal_line_file,
                |_| Ok(()),
            );
            let is_parent_err = matches!(
                parent_err,
                Err(RunnerError::Io { operation: "create signal log parent directory", .. })
            );
            prop_assert!(is_parent_err);

            let log_file = dir.join("nested").join("signals.jsonl");
            let mut expected = String::new();
            for (idx, op) in ops.into_iter().enumerate() {
                let line = format!("{{\"i\":{idx}}}");
                match op {
                    0 => {
                        let res = symbiote_babl_runner::watch::append_signal_line_with_io(
                            &log_file,
                            &line,
                            write_signal_line_file,
                            |_| Ok(()),
                        );
                        prop_assert!(res.is_ok());
                        expected.push_str(&line);
                        expected.push('\n');
                    }
                    1 => {
                        let res = symbiote_babl_runner::watch::append_signal_line_with_io(
                            &log_file,
                            &line,
                            prop_partial_write_err,
                            |_| Ok(()),
                        );
                        let is_write_err = matches!(
                            res,
                            Err(RunnerError::Io { operation: "write watch signal log", .. })
                        );
                        prop_assert!(is_write_err);
                    }
                    2 => {
                        PROP_SYNC_COUNT.store(0, Ordering::SeqCst);
                        let res = symbiote_babl_runner::watch::append_signal_line_with_io(
                            &log_file,
                            &line,
                            write_signal_line_file,
                            prop_fail_first_sync,
                        );
                        let is_sync_err = matches!(
                            res,
                            Err(RunnerError::Io { operation: "sync watch signal log", .. })
                        );
                        prop_assert!(is_sync_err);
                        prop_assert_eq!(PROP_SYNC_COUNT.load(Ordering::SeqCst), 2);
                    }
                    _ => {
                        let res = symbiote_babl_runner::watch::append_signal_line_with_io(
                            &log_file,
                            &line,
                            write_signal_line_file,
                            |_| Err(io::Error::other("prop persistent sync err")),
                        );
                        let is_rb_err = matches!(
                            res,
                            Err(RunnerError::Io {
                                operation: "rollback watch signal log",
                                ref detail,
                            }) if detail.contains("prop persistent sync err")
                                && detail.contains("rollback to ")
                        );
                        prop_assert!(is_rb_err);
                    }
                }
                let actual = fs::read_to_string(&log_file).unwrap_or_default();
                prop_assert_eq!(actual, expected.clone());
            }

            if let Ok(lf) = fs::OpenOptions::new().create(true).read(true).append(true).open(&log_file)
                && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop hold")
            {
                let locked = symbiote_babl_runner::watch::append_signal_line_with_io(
                    &log_file,
                    "{\"locked\":true}",
                    write_signal_line_file,
                    |_| Ok(()),
                );
                let is_locked_err = matches!(
                    locked,
                    Err(RunnerError::SignalLogLocked { .. })
                );
                prop_assert!(is_locked_err);
                drop(held);
            }

            // Torn tail before append: sync failure fails closed; clean sync repairs tail then appends.
            let torn_payload = format!("{expected}{{\"torn\":true");
            if fs::write(&log_file, torn_payload.as_bytes()).is_ok() {
                let torn_sync_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                    &log_file,
                    "{\"after_torn\":true}",
                    write_signal_line_file,
                    |_| Err(io::Error::other("prop tail sync err")),
                );
                let is_tail_err = matches!(
                    torn_sync_err,
                    Err(RunnerError::Io {
                        operation: "truncate torn watch signal log tail",
                        ..
                    })
                );
                prop_assert!(is_tail_err);
            }
            if fs::write(&log_file, torn_payload.as_bytes()).is_ok() {
                let repaired = symbiote_babl_runner::watch::append_signal_line_with_io(
                    &log_file,
                    "{\"after_torn\":true}",
                    write_signal_line_file,
                    |_| Ok(()),
                );
                prop_assert!(repaired.is_ok());
                expected.push_str("{\"after_torn\":true}\n");
                prop_assert_eq!(fs::read_to_string(&log_file).unwrap_or_default(), expected);
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod load_signal_log {
    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn ignores_uncommitted_tail_readonly_and_rejects_damaged_complete_lines(
            cut_offset in 0usize..80,
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-load-signal-log", case_id);
            let missing = dir.join("missing.jsonl");
            let empty = load_signal_log(&missing);
            prop_assert!(empty.is_ok());
            if let Ok((recs, log)) = empty {
                prop_assert!(recs.is_empty());
                prop_assert_eq!(log.len(), 0);
            }
            prop_assert!(!missing.exists());

            let dir_err = matches!(
                load_signal_log(&dir),
                Err(RunnerError::Io { operation: "read watch signal log", .. })
            );
            prop_assert!(dir_err);

            let first_line = LOG.lines().next().unwrap_or("");
            let second_line = LOG.lines().nth(1).unwrap_or("");
            let cut = cut_offset.min(second_line.len());
            let torn = format!("{first_line}\n{}", &second_line[..cut]);
            let log_path = dir.join("signals.jsonl");
            if fs::write(&log_path, torn.as_bytes()).is_ok() {
                let loaded = load_signal_log(&log_path);
                prop_assert!(loaded.is_ok());
                if let Ok((recs, _)) = loaded {
                    prop_assert_eq!(recs.len(), 1);
                }
                prop_assert_eq!(fs::read(&log_path).ok(), Some(torn.into_bytes()));
            }

            if fs::write(&log_path, b"\xff\xfe\n").is_ok() {
                let utf8_err = matches!(
                    load_signal_log(&log_path),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(utf8_err);
            }

            if fs::write(&log_path, format!("{first_line}\n{{bad}}\n")).is_ok() {
                let bad_err = matches!(
                    load_signal_log(&log_path),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(bad_err);
            }

            drop(fs::remove_dir_all(&dir));
        }

        #[test]
        fn loads_missing_mixed_and_rejects_dir_or_bad_lines(
            seq in 1u64..1000,
            case in any::<u32>(),
        ) {
            use symbiote_babl_runner::babl_f::BABLF_BACKTEST_PRODUCER_ID;
            use symbiote_runtime::encode_babl_signal_record;

            let dir = prop_temp_dir("load-log", case);
            let missing = dir.join("none.jsonl");
            let empty = load_signal_log(&missing);
            prop_assert!(empty.is_ok());
            if let Ok((recs, log)) = empty {
                prop_assert!(recs.is_empty());
                prop_assert!(log.is_empty());
            }
            prop_assert!(load_signal_log(&dir).is_err());

            let v2_watch = include_str!(
                "../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl"
            );
            let mut tmp = symbiote_babl::SignalLog::with_defaults();
            if let (Ok(oid), Ok(summary), Ok(id)) = (
                GitOid::try_new(OID_1),
                SignalSummary::try_new("prop babl".to_owned()),
                EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, seq),
            ) && let Ok(ev) = parse_signal_event_params(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::SoftLimit,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary,
                    target_layer: Some(PreventionLayer::Evaluation),
                    witness: None,
                }),
            }) && let Ok(acc) = tmp.admit(id, ev)
            {
                let path = dir.join("signals.jsonl");
                let line = encode_babl_signal_record(&acc);
                let content = format!("{v2_watch}\n{line}\n");
                prop_assert!(fs::write(&path, content).is_ok());
                let loaded = load_signal_log(&path);
                prop_assert!(loaded.is_ok());
                if let Ok((recs, log)) = loaded {
                    prop_assert_eq!(recs.len(), 2);
                    prop_assert_eq!(log.len(), 3);
                }
                prop_assert!(fs::write(&path, "not-json\n").is_ok());
                prop_assert!(load_signal_log(&path).is_err());
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod repair_and_load_signal_log {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn truncates_uncommitted_tail_under_lock_and_refuses_damaged_complete_lines(
            cut_offset in 1usize..80,
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-repair-load-signal-log", case_id);
            let missing = dir.join("missing.jsonl");
            let empty = repair_and_load_signal_log(&missing);
            prop_assert!(empty.is_ok());
            if let Ok((recs, _)) = empty {
                prop_assert!(recs.is_empty());
            }
            prop_assert!(!missing.exists());

            let dir_err = matches!(
                repair_and_load_signal_log(&dir),
                Err(RunnerError::Io { operation: "open watch signal log", .. })
            );
            prop_assert!(dir_err);

            let first_line = LOG.lines().next().unwrap_or("");
            let second_line = LOG.lines().nth(1).unwrap_or("");
            let committed = format!("{first_line}\n");
            let cut = cut_offset.min(second_line.len());
            let torn = format!("{committed}{}", &second_line[..cut]);
            let log_path = dir.join("signals.jsonl");

            // Held lock fails closed without truncating.
            if fs::write(&log_path, torn.as_bytes()).is_ok()
                && let Ok(lf) = fs::OpenOptions::new().read(true).append(true).open(&log_path)
                && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop hold")
            {
                let lock_err = matches!(
                    repair_and_load_signal_log(&log_path),
                    Err(RunnerError::SignalLogLocked { .. })
                );
                prop_assert!(lock_err);
                prop_assert_eq!(fs::read(&log_path).ok(), Some(torn.as_bytes().to_vec()));
                drop(held);
            }

            // Sync failure during repair fails closed.
            if fs::write(&log_path, torn.as_bytes()).is_ok() {
                let sync_err = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(|_| Err(io::Error::other("prop repair sync"))),
                    || repair_and_load_signal_log(&log_path),
                );
                let is_sync_err = matches!(
                    sync_err,
                    Err(RunnerError::Io { operation: "truncate torn watch signal log tail", .. })
                );
                prop_assert!(is_sync_err);
            }

            // Clean repair truncates and syncs once.
            if fs::write(&log_path, torn.as_bytes()).is_ok() {
                let syncs = Rc::new(Cell::new(0usize));
                let syncs_ref = Rc::clone(&syncs);
                let repaired = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(move |_| {
                        syncs_ref.set(syncs_ref.get() + 1);
                        Ok(())
                    }),
                    || repair_and_load_signal_log(&log_path),
                );
                prop_assert!(repaired.is_ok());
                if let Ok((recs, _)) = repaired {
                    prop_assert_eq!(recs.len(), 1);
                }
                prop_assert_eq!(syncs.get(), 1);
                prop_assert_eq!(fs::read_to_string(&log_path).ok(), Some(committed.clone()));
            }

            // Complete trailing JSON without newline is also dropped.
            if fs::write(&log_path, LOG.trim_end()).is_ok() {
                let dropped = repair_and_load_signal_log(&log_path);
                prop_assert!(dropped.is_ok());
                if let Ok((recs, _)) = dropped {
                    prop_assert_eq!(recs.len(), 1);
                }
                prop_assert_eq!(fs::read_to_string(&log_path).ok(), Some(committed.clone()));
            }

            if fs::write(&log_path, b"\xff\xfe\n").is_ok() {
                let utf8_err = matches!(
                    repair_and_load_signal_log(&log_path),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(utf8_err);
            }

            let damaged_with_torn = format!("{committed}{{bad}}\n{{\"torn\"");
            if fs::write(&log_path, &damaged_with_torn).is_ok() {
                let bad_err = matches!(
                    repair_and_load_signal_log(&log_path),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(bad_err);
                prop_assert_eq!(fs::read_to_string(&log_path).ok(), Some(damaged_with_torn));
            }

            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod emit_signal_record_from_parts {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn mixed_emits_and_sync_failures_keep_last_seq_and_disk_in_strict_parity(
            ops in prop::collection::vec(0u8..3, 1..8),
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-emit-parts", case_id);
            let log_file = dir.join("signals.jsonl");
            if let (Ok(oid), Ok(e1_ref), Ok(sim_tag)) = (
                GitOid::try_new(OID_1),
                EventId::try_new(WATCH_PRODUCER_ID, 1),
                RequirementTag::parse(WATCH_DST_FAILURE_TAG),
            ) {
                let mut max_seq = i64::MAX as u64;
                prop_assert!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &log_file,
                        &mut max_seq,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "ok".to_owned(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    )
                    .is_err()
                );
                let mut zero = 0u64;
                prop_assert!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &log_file,
                        &mut zero,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        String::new(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    )
                    .is_err()
                );
                prop_assert!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &log_file,
                        &mut zero,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "ok".to_owned(),
                        vec![e1_ref, e1_ref],
                        vec![],
                        None,
                        None,
                        None,
                    )
                    .is_err()
                );
                prop_assert!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &log_file,
                        &mut zero,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "ok".to_owned(),
                        vec![],
                        vec![sim_tag.clone(), sim_tag],
                        None,
                        None,
                        None,
                    )
                    .is_err()
                );
                prop_assert!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &log_file,
                        &mut zero,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Accepted,
                        "ok".to_owned(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    )
                    .is_err()
                );
                prop_assert!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        Path::new(""),
                        &mut zero,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "ok".to_owned(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    )
                    .is_err()
                );

                let mut last_seq = 0u64;
                let mut last_id: Option<EventId> = None;
                for (step, op) in ops.into_iter().enumerate() {
                    let parents: Vec<EventId> = last_id.into_iter().collect();
                    let summary = format!("step {step}");
                    match op {
                        0 => {
                            let id = symbiote_babl_runner::watch::emit_signal_record_from_parts(
                                &log_file,
                                &mut last_seq,
                                &oid,
                                WatchPassKind::StaticVerify,
                                ClaimStatus::Observed,
                                summary,
                                parents,
                                vec![],
                                None,
                                None,
                                None,
                            );
                            prop_assert!(id.is_ok());
                            if let Ok(emitted) = id {
                                prop_assert_eq!(*emitted.seq(), last_seq);
                                last_id = Some(emitted);
                            }
                        }
                        1 => {
                            let before_seq = last_seq;
                            let before_bytes = fs::read(&log_file).unwrap_or_default();
                            let calls = Rc::new(Cell::new(0usize));
                            let calls_ref = Rc::clone(&calls);
                            let res = symbiote_runtime::sync_probe::with_sync(
                                Rc::new(move |_| {
                                    let n = calls_ref.get();
                                    calls_ref.set(n + 1);
                                    if n == 0 {
                                        Err(io::Error::other("prop emit sync err"))
                                    } else {
                                        Ok(())
                                    }
                                }),
                                || {
                                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                                        &log_file,
                                        &mut last_seq,
                                        &oid,
                                        WatchPassKind::DstSweep,
                                        ClaimStatus::Observed,
                                        summary,
                                        parents,
                                        vec![],
                                        None,
                                        None,
                                        None,
                                    )
                                },
                            );
                            let is_sync_err = matches!(
                                res,
                                Err(RunnerError::Io { operation: "sync watch signal log", .. })
                            );
                            prop_assert!(is_sync_err);
                            prop_assert_eq!(last_seq, before_seq);
                            prop_assert_eq!(fs::read(&log_file).unwrap_or_default(), before_bytes);
                        }
                        _ => {
                            let before_seq = last_seq;
                            let before_bytes = fs::read(&log_file).unwrap_or_default();
                            let res = symbiote_runtime::sync_probe::with_sync(
                                Rc::new(|_| Err(io::Error::other("prop emit rollback err"))),
                                || {
                                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                                        &log_file,
                                        &mut last_seq,
                                        &oid,
                                        WatchPassKind::DstSweep,
                                        ClaimStatus::Observed,
                                        summary,
                                        parents,
                                        vec![],
                                        None,
                                        None,
                                        None,
                                    )
                                },
                            );
                            let is_rb_err = matches!(
                                res,
                                Err(RunnerError::Io {
                                    operation: "rollback watch signal log",
                                    ref detail,
                                }) if detail.contains("prop emit rollback err")
                                    && detail.contains("rollback to ")
                            );
                            prop_assert!(is_rb_err);
                            prop_assert_eq!(last_seq, before_seq);
                            prop_assert_eq!(fs::read(&log_file).unwrap_or_default(), before_bytes);
                        }
                    }

                    let loaded = load_signal_log(&log_file);
                    prop_assert!(loaded.is_ok());
                    if let Ok((records, log)) = loaded {
                        prop_assert_eq!(records.len() as u64, last_seq);
                        prop_assert_eq!(log.len() as u64, last_seq);
                        for (idx, rec) in records.iter().enumerate() {
                            prop_assert_eq!(*rec.event_id.seq(), (idx as u64) + 1);
                        }
                    }
                }

                // Stale caller cursor reads latest producer-7 head under lock and advances monotonically.
                let mut stale_seq = 0u64;
                let expected_next = last_seq + 1;
                let stale_res = symbiote_babl_runner::watch::emit_signal_record_from_parts(
                    &log_file,
                    &mut stale_seq,
                    &oid,
                    WatchPassKind::StaticVerify,
                    ClaimStatus::Observed,
                    "stale watcher".to_owned(),
                    vec![],
                    vec![],
                    None,
                    None,
                    None,
                );
                prop_assert!(stale_res.is_ok());
                if let Ok(emitted) = stale_res {
                    prop_assert_eq!(*emitted.seq(), expected_next);
                    prop_assert_eq!(stale_seq, expected_next);
                }

                // Held lock fails closed with SignalLogLocked without advancing cursor.
                if let Ok(lf) = fs::OpenOptions::new().read(true).append(true).open(&log_file)
                    && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop emit lock")
                {
                    let mut contended_seq = expected_next;
                    let is_locked = matches!(
                        symbiote_babl_runner::watch::emit_signal_record_from_parts(
                            &log_file,
                            &mut contended_seq,
                            &oid,
                            WatchPassKind::StaticVerify,
                            ClaimStatus::Observed,
                            "contended".to_owned(),
                            vec![],
                            vec![],
                            None,
                            None,
                            None,
                        ),
                        Err(RunnerError::SignalLogLocked { .. })
                    );
                    prop_assert!(is_locked);
                    prop_assert_eq!(contended_seq, expected_next);
                    drop(held);
                }

                // Torn tail sync failure fails closed; clean sync repairs torn tail before append.
                let mut with_torn = fs::read(&log_file).unwrap_or_default();
                with_torn.extend_from_slice(b"{\"torn\":true");
                if fs::write(&log_file, &with_torn).is_ok() {
                    let mut torn_seq = expected_next;
                    let torn_err = symbiote_runtime::sync_probe::with_sync(
                        Rc::new(|_| Err(io::Error::other("prop watch tail fail"))),
                        || {
                            symbiote_babl_runner::watch::emit_signal_record_from_parts(
                                &log_file,
                                &mut torn_seq,
                                &oid,
                                WatchPassKind::StaticVerify,
                                ClaimStatus::Observed,
                                "torn fail".to_owned(),
                                vec![],
                                vec![],
                                None,
                                None,
                                None,
                            )
                        },
                    );
                    let is_torn_err = matches!(
                        torn_err,
                        Err(RunnerError::Io {
                            operation: "truncate torn watch signal log tail",
                            ..
                        })
                    );
                    prop_assert!(is_torn_err);
                    drop(fs::write(&log_file, &with_torn));
                    let after_torn = symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &log_file,
                        &mut torn_seq,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "torn ok".to_owned(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    );
                    prop_assert!(after_torn.is_ok());
                    prop_assert_eq!(torn_seq, expected_next + 1);
                }

                // Blocked parent directory and disk overflow fail closed.
                let blk = dir.join("blk");
                drop(fs::write(&blk, b"x"));
                let mut blk_seq = 0u64;
                let is_parent_err = matches!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &blk.join("w.jsonl"),
                        &mut blk_seq,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "blk".to_owned(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    ),
                    Err(RunnerError::Io { operation: "create signal log parent directory", .. })
                );
                prop_assert!(is_parent_err);

                let corrupt_file = dir.join("corrupt.jsonl");
                drop(fs::write(&corrupt_file, "{bad}\n"));
                let mut corrupt_seq = 0u64;
                let is_corrupt_err = matches!(
                    symbiote_babl_runner::watch::emit_signal_record_from_parts(
                        &corrupt_file,
                        &mut corrupt_seq,
                        &oid,
                        WatchPassKind::StaticVerify,
                        ClaimStatus::Observed,
                        "corrupt".to_owned(),
                        vec![],
                        vec![],
                        None,
                        None,
                        None,
                    ),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(is_corrupt_err);

                let ov_file = dir.join("ov.jsonl");
                let mut max_minus_one = (i64::MAX as u64) - 1;
                if symbiote_babl_runner::watch::emit_signal_record_from_parts(
                    &ov_file,
                    &mut max_minus_one,
                    &oid,
                    WatchPassKind::StaticVerify,
                    ClaimStatus::Observed,
                    "max".to_owned(),
                    vec![],
                    vec![],
                    None,
                    None,
                    None,
                )
                .is_ok()
                {
                    let mut fresh = 0u64;
                    let is_ov_err = matches!(
                        symbiote_babl_runner::watch::emit_signal_record_from_parts(
                            &ov_file,
                            &mut fresh,
                            &oid,
                            WatchPassKind::StaticVerify,
                            ClaimStatus::Observed,
                            "ov".to_owned(),
                            vec![],
                            vec![],
                            None,
                            None,
                            None,
                        ),
                        Err(RunnerError::InvalidConfig { field: "watch_event_id", .. })
                    );
                    prop_assert!(is_ov_err);
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod reader_matches_bounded_bytes {
    use super::*;

    struct PropCountingReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl io::Read for PropCountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rem = &self.data[self.pos..];
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct PropErrReader;

    impl io::Read for PropErrReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("prop read fail"))
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn enforces_exact_match_and_bounded_read_cap(
            payload in "[a-z0-9]{1,24}",
            extra in "[a-z0-9]{1,24}",
        ) {
            let bytes = payload.as_bytes();
            let max_bytes = bytes.len();

            let mut exact = PropCountingReader { data: bytes, pos: 0 };
            prop_assert!(reader_matches_bounded_bytes(&mut exact, bytes, max_bytes));
            prop_assert_eq!(exact.pos, bytes.len());

            let mut shorter = PropCountingReader { data: &bytes[..bytes.len() - 1], pos: 0 };
            prop_assert!(!reader_matches_bounded_bytes(&mut shorter, bytes, max_bytes));

            let mut overlong = Vec::with_capacity(bytes.len() + extra.len());
            overlong.extend_from_slice(bytes);
            overlong.extend_from_slice(extra.as_bytes());
            let mut over_reader = PropCountingReader { data: &overlong, pos: 0 };
            prop_assert!(!reader_matches_bounded_bytes(&mut over_reader, bytes, max_bytes));
            prop_assert_eq!(over_reader.pos, max_bytes + 1);

            let mut err_reader = PropErrReader;
            prop_assert!(!reader_matches_bounded_bytes(&mut err_reader, bytes, max_bytes));
        }
    }
}

mod persist_pass_output_artifact_with_io {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn preserves_colliding_temp_and_cleans_up_owned_temp_on_failure(
            payload in "[a-z0-9]{1,16}",
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-persist-art-io", case_id);
            let log_file = dir.join("signals.jsonl");
            if let (Some(id1), Some(id2), Some(id3), Some(id4), Some(id5)) = (
                NonZeroU32::new(301),
                NonZeroU32::new(302),
                NonZeroU32::new(303),
                NonZeroU32::new(304),
                NonZeroU32::new(305),
            ) {
                let t1 = ManualTempIdPort::new(dir.clone(), id1);
                prop_assert!(
                    persist_pass_output_artifact_with_io(
                        &log_file,
                        &t1,
                        payload.as_bytes(),
                        payload.len().saturating_sub(1),
                        ArtifactDigest::sha256_from_bytes,
                        write_artifact_bytes_file,
                        |_| Ok(()),
                    )
                    .is_err()
                );
                prop_assert!(
                    persist_pass_output_artifact_with_io(
                        &log_file,
                        &t1,
                        payload.as_bytes(),
                        MAX_WATCH_PASS_OUTPUT_BYTES,
                        |_| Err(ArtifactDigestError::InvalidHex),
                        write_artifact_bytes_file,
                        |_| Ok(()),
                    )
                    .is_err()
                );
                let blocker = dir.join("blocker");
                drop(fs::write(&blocker, b"x"));
                prop_assert!(
                    persist_pass_output_artifact_with_io(
                        &blocker.join("s.jsonl"),
                        &t1,
                        payload.as_bytes(),
                        MAX_WATCH_PASS_OUTPUT_BYTES,
                        ArtifactDigest::sha256_from_bytes,
                        write_artifact_bytes_file,
                        |_| Ok(()),
                    )
                    .is_err()
                );

                let d = persist_pass_output_artifact_with_io(
                    &log_file,
                    &t1,
                    payload.as_bytes(),
                    payload.len(),
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                );
                prop_assert!(d.is_ok());
                if let Ok(digest) = d {
                    // Verified matching existing file skips temp write and sync.
                    prop_assert_eq!(
                        persist_pass_output_artifact_with_io(
                            &log_file,
                            &t1,
                            payload.as_bytes(),
                            payload.len(),
                            ArtifactDigest::sha256_from_bytes,
                            |_, _| Err(RunnerError::Io {
                                operation: "w",
                                detail: "must skip".to_owned(),
                            }),
                            |_| Err(io::Error::other("must skip")),
                        )
                        .ok(),
                        Some(digest.clone())
                    );
                    prop_assert_eq!(
                        FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file)).get(&digest),
                        ArtifactLookup::Available(payload.as_bytes().to_vec())
                    );

                    // Shorter and overlong (> max_bytes) damaged files are atomically replaced.
                    let final_path = watch_artifacts_dir(&log_file).join(digest.storage_file_name());
                    let shorter = &payload.as_bytes()[..payload.len().saturating_sub(1)];
                    let mut overlong = payload.as_bytes().to_vec();
                    overlong.push(b'!');
                    for damaged in [shorter, overlong.as_slice()] {
                        drop(fs::write(&final_path, damaged));
                        prop_assert_eq!(
                            persist_pass_output_artifact_with_io(
                                &log_file,
                                &t1,
                                payload.as_bytes(),
                                payload.len(),
                                ArtifactDigest::sha256_from_bytes,
                                write_artifact_bytes_file,
                                |_| Ok(()),
                            )
                            .ok(),
                            Some(digest.clone())
                        );
                        prop_assert_eq!(fs::read(&final_path).ok(), Some(payload.as_bytes().to_vec()));
                    }

                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::{PermissionsExt as _, symlink};

                        let outside = dir.join("prop-outside");
                        drop(fs::write(&outside, payload.as_bytes()));
                        drop(fs::remove_file(&final_path));
                        drop(symlink(&outside, &final_path));
                        prop_assert_eq!(
                            persist_pass_output_artifact_with_io(
                                &log_file,
                                &t1,
                                payload.as_bytes(),
                                payload.len(),
                                ArtifactDigest::sha256_from_bytes,
                                write_artifact_bytes_file,
                                |_| Ok(()),
                            )
                            .ok(),
                            Some(digest.clone())
                        );
                        prop_assert!(
                            fs::symlink_metadata(&final_path)
                                .is_ok_and(|meta| meta.file_type().is_file())
                        );
                        prop_assert_eq!(fs::read(&final_path).ok(), Some(payload.as_bytes().to_vec()));

                        drop(fs::write(&final_path, shorter));
                        drop(fs::set_permissions(&final_path, fs::Permissions::from_mode(0o000)));
                        prop_assert_eq!(
                            persist_pass_output_artifact_with_io(
                                &log_file,
                                &t1,
                                payload.as_bytes(),
                                payload.len(),
                                ArtifactDigest::sha256_from_bytes,
                                write_artifact_bytes_file,
                                |_| Ok(()),
                            )
                            .ok(),
                            Some(digest.clone())
                        );
                        prop_assert_eq!(fs::read(&final_path).ok(), Some(payload.as_bytes().to_vec()));
                    }
                }

                let col_bytes = format!("col-{payload}");
                if let Ok(d_col) = ArtifactDigest::sha256_from_bytes(col_bytes.as_bytes()) {
                    let t2 = ManualTempIdPort::new(dir.clone(), id2);
                    let col_tmp = watch_artifacts_dir(&log_file)
                        .join(format!(".{}-302-1.tmp", d_col.storage_file_name()));
                    drop(fs::write(&col_tmp, b"keep"));
                    prop_assert!(
                        persist_pass_output_artifact_with_io(
                            &log_file,
                            &t2,
                            col_bytes.as_bytes(),
                            MAX_WATCH_PASS_OUTPUT_BYTES,
                            ArtifactDigest::sha256_from_bytes,
                            write_artifact_bytes_file,
                            |_| Ok(()),
                        )
                        .is_err()
                    );
                    prop_assert_eq!(fs::read(&col_tmp).ok(), Some(b"keep".to_vec()));
                }

                let wf_bytes = format!("wf-{payload}");
                if let Ok(d_wf) = ArtifactDigest::sha256_from_bytes(wf_bytes.as_bytes()) {
                    let t3 = ManualTempIdPort::new(dir.clone(), id3);
                    let wf_tmp = watch_artifacts_dir(&log_file)
                        .join(format!(".{}-303-1.tmp", d_wf.storage_file_name()));
                    let wf_err = persist_pass_output_artifact_with_io(
                        &log_file,
                        &t3,
                        wf_bytes.as_bytes(),
                        MAX_WATCH_PASS_OUTPUT_BYTES,
                        ArtifactDigest::sha256_from_bytes,
                        |_, _| Err(RunnerError::Io { operation: "w", detail: "w".to_owned() }),
                        |_| Ok(()),
                    )
                    .is_err();
                    prop_assert!(wf_err);
                    prop_assert!(!wf_tmp.exists());
                }

                let sf_bytes = format!("sf-{payload}");
                if let Ok(d_sf) = ArtifactDigest::sha256_from_bytes(sf_bytes.as_bytes()) {
                    let t4 = ManualTempIdPort::new(dir.clone(), id4);
                    let sf_tmp = watch_artifacts_dir(&log_file)
                        .join(format!(".{}-304-1.tmp", d_sf.storage_file_name()));
                    prop_assert!(
                        persist_pass_output_artifact_with_io(
                            &log_file,
                            &t4,
                            sf_bytes.as_bytes(),
                            MAX_WATCH_PASS_OUTPUT_BYTES,
                            ArtifactDigest::sha256_from_bytes,
                            write_artifact_bytes_file,
                            |_| Err(io::Error::other("s")),
                        )
                        .is_err()
                    );
                    prop_assert!(!sf_tmp.exists());
                }

                let ren_bytes = format!("ren-{payload}");
                if let Ok(d_ren) = ArtifactDigest::sha256_from_bytes(ren_bytes.as_bytes()) {
                    let t5 = ManualTempIdPort::new(dir.clone(), id5);
                    drop(fs::create_dir_all(
                        watch_artifacts_dir(&log_file).join(d_ren.storage_file_name()),
                    ));
                    let ren_tmp = watch_artifacts_dir(&log_file)
                        .join(format!(".{}-305-1.tmp", d_ren.storage_file_name()));
                    prop_assert!(
                        persist_pass_output_artifact_with_io(
                            &log_file,
                            &t5,
                            ren_bytes.as_bytes(),
                            MAX_WATCH_PASS_OUTPUT_BYTES,
                            ArtifactDigest::sha256_from_bytes,
                            write_artifact_bytes_file,
                            |_| Ok(()),
                        )
                        .is_err()
                    );
                    prop_assert!(!ren_tmp.exists());
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod persist_pass_output_artifact {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn persists_and_syncs_pass_bytes(
            payload in "[a-z0-9]{1,24}",
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-persist-art", case_id);
            let log_file = dir.join("signals.jsonl");
            if let Some(id) = NonZeroU32::new(311) {
                let temp_id = ManualTempIdPort::new(dir.clone(), id);
                let syncs = Rc::new(Cell::new(0usize));
                let syncs_ref = Rc::clone(&syncs);
                let res = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(move |_| {
                        syncs_ref.set(syncs_ref.get() + 1);
                        Ok(())
                    }),
                    || persist_pass_output_artifact(&log_file, &temp_id, payload.as_bytes()),
                );
                prop_assert!(res.is_ok());
                prop_assert_eq!(syncs.get(), 1);
                if let Ok(digest) = res {
                    let syncs_ref2 = Rc::clone(&syncs);
                    let same = symbiote_runtime::sync_probe::with_sync(
                        Rc::new(move |_| {
                            syncs_ref2.set(syncs_ref2.get() + 1);
                            Ok(())
                        }),
                        || persist_pass_output_artifact(&log_file, &temp_id, payload.as_bytes()),
                    );
                    prop_assert_eq!(same.ok(), Some(digest.clone()));
                    prop_assert_eq!(syncs.get(), 1);

                    let final_path = watch_artifacts_dir(&log_file).join(digest.storage_file_name());
                    drop(fs::write(&final_path, &payload.as_bytes()[..payload.len() - 1]));
                    let syncs_ref3 = Rc::clone(&syncs);
                    let repaired = symbiote_runtime::sync_probe::with_sync(
                        Rc::new(move |_| {
                            syncs_ref3.set(syncs_ref3.get() + 1);
                            Ok(())
                        }),
                        || persist_pass_output_artifact(&log_file, &temp_id, payload.as_bytes()),
                    );
                    prop_assert_eq!(repaired.ok(), Some(digest.clone()));
                    prop_assert_eq!(syncs.get(), 2);
                    prop_assert_eq!(
                        FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file)).get(&digest),
                        ArtifactLookup::Available(payload.into_bytes())
                    );
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod collect_pass_artifacts_with_tag {
    use core::fmt::Write as _;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn collects_pure_pass_artifacts_without_mutating_state(
            seed in 0u64..1000,
            covered in 1u64..50,
        ) {
            if let (Ok(digest), Some(w), Some(prev_cov)) = (
                ArtifactDigest::sha256_from_bytes(b"prop-collect"),
                SeedWindow::try_new(seed, SeedCount::const_new::<10>()),
                DstCovReading::try_new(covered, 100),
            ) {
                let empty_state = CommitExplorationState::default();
                let fail_line = format!(
                    "DST-FAILURE track=power_loss seed={seed} trials=2 repeats=false replay=\"cmd\" error=E"
                );
                let ok_sweep = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstSweep,
                    WatchPassOutcome::Passed,
                    Some(w),
                    "",
                    &fail_line,
                    None,
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert_eq!(ok_sweep.persisted_window, Some(w));
                prop_assert_eq!(ok_sweep.signals.len(), 1);
                prop_assert_eq!(ok_sweep.signals[0].witness.clone(), None);

                let dst_fail = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstSweep,
                    WatchPassOutcome::OracleFailed,
                    Some(w),
                    "",
                    &fail_line,
                    None,
                    Some(&digest),
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                let is_dst_seed = matches!(
                    dst_fail.signals[0].witness,
                    Some(ReproWitness::DstSeed { seed: s, .. }) if s == seed
                );
                prop_assert!(is_dst_seed);

                let bad_tag = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstSweep,
                    WatchPassOutcome::OracleFailed,
                    None,
                    "",
                    &fail_line,
                    None,
                    Some(&digest),
                    "bad-tag",
                    &empty_state,
                );
                let is_art = matches!(
                    bad_tag.signals[0].witness,
                    Some(ReproWitness::ArtifactEvidence { .. })
                );
                prop_assert!(is_art);

                let harness_fail = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstSweep,
                    WatchPassOutcome::HarnessFailed,
                    Some(w),
                    "",
                    "build failed",
                    Some("compile err".to_owned()),
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert_eq!(harness_fail.persisted_window, None);
                prop_assert_eq!(harness_fail.signals[0].witness.clone(), None);
                prop_assert_eq!(harness_fail.signals[0].detail.as_deref(), Some("compile err"));

                let static_fail = collect_pass_artifacts_with_tag(
                    WatchPassKind::StaticVerify,
                    WatchPassOutcome::OracleFailed,
                    None,
                    "MISSED crates/symbiote-kernel/src/lib.rs:1:1: x",
                    &fail_line,
                    Some("verify err".to_owned()),
                    Some(&digest),
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert!(!static_fail.surviving_mutant_detected);
                let is_static_art = matches!(
                    static_fail.signals[0].witness,
                    Some(ReproWitness::ArtifactEvidence { .. })
                );
                prop_assert!(is_static_art);
                prop_assert!(
                    static_fail.signals[0]
                        .detail
                        .as_deref()
                        .is_some_and(|d| d.starts_with("artifact=") && d.contains("verify err"))
                );

                let cov_none = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstCovProbe,
                    WatchPassOutcome::Passed,
                    None,
                    "no total",
                    "",
                    Some("keep".to_owned()),
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert_eq!(cov_none.persisted_cov_reading, None);
                prop_assert_eq!(cov_none.signals[0].detail.as_deref(), Some("keep"));

                let cov_out = format!("TOTAL 50% (lines: {covered}/100)");
                let cov_first = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstCovProbe,
                    WatchPassOutcome::Passed,
                    None,
                    &cov_out,
                    "",
                    None,
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert_eq!(cov_first.persisted_cov_reading, Some(prev_cov));
                prop_assert!(!cov_first.plateau_detected);

                let prev_state = CommitExplorationState {
                    last_cov_reading: Some(prev_cov),
                    ..CommitExplorationState::default()
                };
                let cov_improved = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstCovProbe,
                    WatchPassOutcome::Passed,
                    None,
                    &format!("TOTAL 60% (lines: {}/100)", covered + 1),
                    "",
                    None,
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &prev_state,
                );
                prop_assert!(!cov_improved.plateau_detected);

                let cov_plateau = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstCovProbe,
                    WatchPassOutcome::Passed,
                    None,
                    &cov_out,
                    "",
                    None,
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &prev_state,
                );
                prop_assert!(cov_plateau.plateau_detected);

                let mut_pass = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstMutantsProbe,
                    WatchPassOutcome::Passed,
                    None,
                    "MISSED crates/symbiote-kernel/src/lib.rs:1:1: x",
                    "",
                    None,
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert!(!mut_pass.surviving_mutant_detected);
                prop_assert_eq!(mut_pass.signals[0].witness.clone(), None);

                let mut_hit = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstMutantsProbe,
                    WatchPassOutcome::OracleFailed,
                    None,
                    "MISSED crates/symbiote-kernel/src/lib.rs:1:1: x",
                    "",
                    Some("mut".to_owned()),
                    Some(&digest),
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert!(mut_hit.surviving_mutant_detected);

                let mut_miss = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstMutantsProbe,
                    WatchPassOutcome::HarnessFailed,
                    None,
                    "err",
                    "",
                    None,
                    Some(&digest),
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert!(!mut_miss.surviving_mutant_detected);
                let is_miss_art = matches!(
                    mut_miss.signals[0].witness,
                    Some(ReproWitness::ArtifactEvidence { .. })
                );
                prop_assert!(is_miss_art);

                // DstSweep overflow emits MAX_PARSED_DST_FAILURES DstSeed signals + 1 overflow notice
                // while preserving persisted_window on OracleFailed and omitting it on HarnessFailed.
                let mut overflow_out = String::new();
                for track in 0..9u8 {
                    for idx in 0..8u64 {
                        let _ = writeln!(
                            overflow_out,
                            "DST-FAILURE track=t{track} seed={} trials=1 repeats=true replay=\"r\" error=E",
                            seed + idx
                        );
                    }
                }
                let overflow_oracle = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstSweep,
                    WatchPassOutcome::OracleFailed,
                    Some(w),
                    &overflow_out,
                    "",
                    None,
                    Some(&digest),
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert_eq!(overflow_oracle.persisted_window, Some(w));
                prop_assert_eq!(overflow_oracle.signals.len(), MAX_PARSED_DST_FAILURES + 1);
                let notice = &overflow_oracle.signals[MAX_PARSED_DST_FAILURES];
                let notice_is_art = matches!(
                    notice.witness,
                    Some(ReproWitness::ArtifactEvidence { .. })
                );
                prop_assert!(notice_is_art);
                prop_assert!(
                    notice
                        .detail
                        .as_deref()
                        .is_some_and(|d| d.contains("72 printed DST failures (64 recorded, 8 omitted)")
                            && d.contains("omitted_tracks(8)=t1,t2,t3,t4,t5,t6,t7,t8"))
                );

                let overflow_harness = collect_pass_artifacts_with_tag(
                    WatchPassKind::DstSweep,
                    WatchPassOutcome::HarnessFailed,
                    Some(w),
                    &overflow_out,
                    "",
                    None,
                    None,
                    WATCH_DST_FAILURE_TAG,
                    &empty_state,
                );
                prop_assert_eq!(overflow_harness.persisted_window, None);
                prop_assert_eq!(overflow_harness.signals.len(), MAX_PARSED_DST_FAILURES + 1);
                prop_assert_eq!(
                    overflow_harness.signals[MAX_PARSED_DST_FAILURES].witness.clone(),
                    None
                );
            }
        }
    }
}

mod execute_watch_with_ports {
    use core::fmt::Write as _;
    use std::collections::BTreeSet;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// Each failure of a finished sweep gets one signal, and the next sweep starts after the
        /// window.
        #[test]
        fn finished_sweep_leaves_a_signal_for_each_failure(
            failed in prop::collection::btree_set(0_u64..25, 1..=8),
            case in any::<u32>(),
        ) {
            let dir = prop_temp_dir("each-failure", case);
            let log = dir.join("signals.jsonl");
            let text = |path: PathBuf| path.to_string_lossy().into_owned();
            let options = build_opts(
                WatchScratchDir::try_new(text(dir.join("scratch"))).ok(),
                SignalLogPath::try_new(text(log.clone())).ok(),
                WatchMaxPasses::const_new::<2>(),
                WatchCycleLimit::Once,
            );
            prop_assert!(options.is_some());
            let clock = Arc::new(ManualClock::new());
            let mut runner = PropWatchRunner::new(Arc::clone(&clock));
            runner.push_ok(&format!("{OID_1}\n"));
            runner.push_wt_add();
            runner.push_ok("");
            runner.push_ok(&format!("{OID_1}\n"));
            let mut output = String::new();
            for seed in &failed {
                let _ = writeln!(
                    output,
                    "DST-FAILURE track=t seed={seed} trials=1 repeats=true replay=\"r\" error=E"
                );
            }
            output.push_str(
                "dst: all 9 seed-window tracks finished start_seed=0 seeds=25 trials=1 (failed: t)",
            );
            runner.push_fail(1, &output);
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let go_on = AtomicBool::new(false);
            if let Some(options) = options {
                let ended =
                    execute_watch_with_ports(&options, &mut runner, &clock, &ids, &wait, &go_on);
                let read = load_signal_log(&log);
                drop(fs::remove_dir_all(&dir));
                prop_assert!(ended.is_ok() && read.is_ok());
                let (records, _) = read.unwrap_or_default();
                let mut seeds = BTreeSet::new();
                for record in &records {
                    if let SignalBody::Observation(ObservationPayload {
                        witness: Some(ReproWitness::DstSeed { seed, .. }),
                        ..
                    }) = record.event.body()
                    {
                        prop_assert!(seeds.insert(*seed));
                    }
                }
                prop_assert_eq!(records.len(), failed.len() + 1);
                prop_assert_eq!(seeds, failed);
                let expected_window = SeedWindow::try_new(0, SeedCount::const_new::<25>());
                for prefix_len in 1..records.len() {
                    prop_assert!(records[prefix_len - 1].seed_window.is_none());
                    let partial_states = rehydrate_commit_states(&records[..prefix_len]);
                    let partial_next: Vec<u64> =
                        partial_states.values().map(|state| state.next_seed).collect();
                    prop_assert_eq!(partial_next, vec![0]);
                }
                prop_assert_eq!(records.last().and_then(|rec| rec.seed_window), expected_window);
                let states = rehydrate_commit_states(&records);
                let next: Vec<u64> = states.values().map(|state| state.next_seed).collect();
                prop_assert_eq!(next, vec![25]);
            }
        }

        #[test]
        fn relative_scratch_dir_unifies_git_target_working_dir_and_cleanup_for_external_repo(
            suffix in "[a-z0-9]{1,8}",
            case in any::<u32>(),
        ) {
            struct RelInspectRunner {
                inner: PropWatchRunner,
                repo: PathBuf,
                added_wt: Vec<String>,
                removed_wt: Vec<String>,
                working_dirs: Vec<(String, bool)>,
                target_dirs: Vec<(String, bool)>,
            }

            impl ProcessRunner for RelInspectRunner {
                fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    let args: Vec<&str> =
                        spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
                    match args.as_slice() {
                        ["-C", _, "worktree", "add", "--detach", path, _] => {
                            self.added_wt.push((*path).to_owned());
                            drop(fs::create_dir_all(self.repo.join(path)));
                            return Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                String::new(),
                                String::new(),
                            ));
                        }
                        ["-C", _, "worktree", "remove", "--force", path] => {
                            self.removed_wt.push((*path).to_owned());
                            return Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                String::new(),
                                String::new(),
                            ));
                        }
                        ["-C", _, "worktree", "prune"] => {
                            return Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                String::new(),
                                String::new(),
                            ));
                        }
                        _ => {}
                    }
                    self.inner.run(spec)
                }

                fn run_with_env_policy(
                    &mut self,
                    spec: &CommandSpec,
                    env: &ChildEnvPolicy,
                    timeout: Option<CliTimeoutSecs>,
                    budget_ms: Option<u64>,
                    cancelled: Option<&AtomicBool>,
                ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                    if let Some(dir) = spec.working_dir.as_ref() {
                        let s = dir.as_str().to_owned();
                        self.working_dirs.push((s.clone(), Path::new(&s).is_dir()));
                    }
                    if let SharedBuildCacheMode::SharedTargetDir(target) = env.build_cache() {
                        let s = target.as_str().to_owned();
                        self.target_dirs.push((s.clone(), Path::new(&s).is_dir()));
                    }
                    self.inner.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
                }
            }

            let dir = prop_temp_dir("rel-scratch", case);
            let rel_scratch =
                format!("target/watch-prop-rel-{}-{case}-{suffix}", std::process::id());
            if let Ok(abs_scratch) = std::path::absolute(Path::new(&rel_scratch)) {
                drop(fs::remove_dir_all(&abs_scratch));
                let stale_wt = abs_scratch.join(format!("{WATCH_WORKTREE_PREFIX}stale-0"));
                drop(fs::create_dir_all(&stale_wt));
                let log = dir.join("signals.jsonl");
                let text = |path: PathBuf| path.to_string_lossy().into_owned();
                if let (Some(mut options), Ok(repo_path)) = (
                    build_opts(
                        WatchScratchDir::try_new(rel_scratch.clone()).ok(),
                        SignalLogPath::try_new(text(log)).ok(),
                        WatchMaxPasses::const_new::<1>(),
                        WatchCycleLimit::Once,
                    ),
                    WatchRepoPath::try_new(text(dir.clone())),
                ) {
                    options.repo_path = repo_path;
                    let clock = Arc::new(ManualClock::new());
                    let mut inner = PropWatchRunner::new(Arc::clone(&clock));
                    inner.push_ok(&format!("{OID_1}\n"));
                    inner.push_ok("");
                    let mut runner = RelInspectRunner {
                        inner,
                        repo: dir.clone(),
                        added_wt: Vec::new(),
                        removed_wt: Vec::new(),
                        working_dirs: Vec::new(),
                        target_dirs: Vec::new(),
                    };
                    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
                    let wait = ManualDrainWait::new(Arc::clone(&clock));
                    let go_on = AtomicBool::new(false);
                    let res =
                        execute_watch_with_ports(&options, &mut runner, &clock, &ids, &wait, &go_on);
                    prop_assert!(res.is_ok());
                    if let Ok(report) = res {
                        prop_assert_eq!(Path::new(report.scratch_dir.as_str()), abs_scratch.as_path());
                        prop_assert_eq!(report.cleaned_worktrees, 2);
                    }
                    prop_assert!(!stale_wt.exists());
                    prop_assert_eq!(runner.added_wt.len(), 1);
                    if let Some(pinned) = runner.added_wt.first() {
                        prop_assert!(Path::new(pinned).is_absolute());
                        prop_assert!(Path::new(pinned).starts_with(&abs_scratch));
                        prop_assert!(!Path::new(pinned).exists());
                        prop_assert_eq!(runner.working_dirs, vec![(pinned.clone(), true)]);
                        prop_assert_eq!(
                            runner.removed_wt,
                            vec![stale_wt.to_string_lossy().into_owned(), pinned.clone()]
                        );
                    }
                    prop_assert_eq!(runner.target_dirs.len(), 1);
                    if let Some((target, existed)) = runner.target_dirs.first() {
                        prop_assert!(*existed);
                        prop_assert!(Path::new(target).is_absolute());
                        prop_assert!(Path::new(target).starts_with(&abs_scratch));
                        prop_assert!(!Path::new(target).exists());
                    }
                }
                drop(fs::remove_dir_all(&abs_scratch));
            }
            drop(fs::remove_dir_all(&dir));
        }

        /// When printed failures exceed `MAX_PARSED_DST_FAILURES`, watch records round-robin
        /// witnesses across failing tracks, appends an explicit overflow notice, and advances
        /// the seed window.
        #[test]
        fn overflowing_sweep_emits_round_robin_witnesses_and_overflow_notice(
            extra_tracks in 1u8..=4u8,
            case in any::<u32>(),
        ) {
            let track_count = 8u8 + extra_tracks;
            let total_failures = usize::from(track_count) * 8;
            let dir = prop_temp_dir("overflow-failures", case);
            let log = dir.join("signals.jsonl");
            let text = |path: PathBuf| path.to_string_lossy().into_owned();
            let options = build_opts(
                WatchScratchDir::try_new(text(dir.join("scratch"))).ok(),
                SignalLogPath::try_new(text(log.clone())).ok(),
                WatchMaxPasses::const_new::<2>(),
                WatchCycleLimit::Once,
            );
            prop_assert!(options.is_some());
            let clock = Arc::new(ManualClock::new());
            let mut runner = PropWatchRunner::new(Arc::clone(&clock));
            runner.push_ok(&format!("{OID_1}\n"));
            runner.push_wt_add();
            runner.push_ok("");
            runner.push_ok(&format!("{OID_1}\n"));
            let mut output = String::new();
            for track in 0..track_count {
                for seed in 0..8u64 {
                    let _ = writeln!(
                        output,
                        "DST-FAILURE track=t{track} seed={seed} trials=1 repeats=true replay=\"r\" error=E"
                    );
                }
            }
            output.push_str(
                "dst: all 12 seed-window tracks finished start_seed=0 seeds=25 trials=1 (failed: many)",
            );
            runner.push_fail(1, &output);
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let go_on = AtomicBool::new(false);
            if let Some(options) = options {
                let ended =
                    execute_watch_with_ports(&options, &mut runner, &clock, &ids, &wait, &go_on);
                let read = load_signal_log(&log);
                drop(fs::remove_dir_all(&dir));
                prop_assert!(ended.is_ok() && read.is_ok());
                let (records, _) = read.unwrap_or_default();
                prop_assert_eq!(records.len(), 1 + MAX_PARSED_DST_FAILURES + 1);
                let states = rehydrate_commit_states(&records);
                let next: Vec<u64> = states.values().map(|state| state.next_seed).collect();
                prop_assert_eq!(next, vec![25]);

                let expected_header = format!(
                    "{total_failures} printed DST failures ({MAX_PARSED_DST_FAILURES} recorded, {} omitted)",
                    total_failures - MAX_PARSED_DST_FAILURES
                );
                let overflow_summary = match records.last().map(|r| r.event.body()) {
                    Some(SignalBody::Observation(obs)) => obs.summary.as_str(),
                    _ => "",
                };
                prop_assert!(overflow_summary.contains(&expected_header));
            }
        }
    }
}

mod resolve_absolute_scratch_dir_with {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn covers_valid_and_fail_closed_absolutization_paths(seg in "[a-z0-9_-]{1,12}") {
            let rel = PathBuf::from(&seg);
            let ok = resolve_absolute_scratch_dir_with(&rel, |raw| {
                Ok(PathBuf::from("/abs/prop-root").join(raw))
            });
            let expected = format!("/abs/prop-root/{seg}");
            prop_assert_eq!(ok.as_ref().map(WatchScratchDir::as_str), Ok(expected.as_str()));

            let io_err = resolve_absolute_scratch_dir_with(&rel, |_| {
                Err(io::Error::other("cwd missing"))
            });
            let is_io = matches!(
                io_err,
                Err(RunnerError::Io { operation: "absolutize scratch directory", ref detail })
                    if detail.contains("cwd missing")
            );
            prop_assert!(is_io);

            let rel_err = resolve_absolute_scratch_dir_with(&rel, |raw| Ok(raw.to_path_buf()));
            let is_rel = matches!(
                rel_err,
                Err(RunnerError::InvalidConfig { field: "scratch_dir", ref detail })
                    if detail.contains("must be absolute")
            );
            prop_assert!(is_rel);

            #[cfg(unix)]
            {
                use std::ffi::OsString;
                use std::os::unix::ffi::OsStringExt as _;

                let utf8_err = resolve_absolute_scratch_dir_with(&rel, |_| {
                    Ok(PathBuf::from(OsString::from_vec(vec![b'/', 0xff, b'p'])))
                });
                let is_utf8 = matches!(
                    utf8_err,
                    Err(RunnerError::InvalidConfig { field: "scratch_dir", ref detail })
                        if detail.contains("UTF-8")
                );
                prop_assert!(is_utf8);
            }

            let over_err = resolve_absolute_scratch_dir_with(&rel, |_| {
                Ok(PathBuf::from(format!("/{}", "a".repeat(4096))))
            });
            let is_over = matches!(
                over_err,
                Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
            );
            prop_assert!(is_over);
        }
    }
}

mod resolve_absolute_scratch_dir {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn absolutizes_relative_and_absolute_paths_and_rejects_invalid_inputs(
            seg in "[a-z0-9_-]{1,12}",
        ) {
            let rel = PathBuf::from("target").join(&seg);
            if let Ok(expected_rel) = std::path::absolute(&rel) {
                let resolved = resolve_absolute_scratch_dir(&rel);
                prop_assert!(resolved.is_ok());
                if let Ok(dir) = resolved {
                    prop_assert!(Path::new(dir.as_str()).is_absolute());
                    prop_assert_eq!(Path::new(dir.as_str()), expected_rel.as_path());
                }
            }

            let abs_str = format!("/tmp/prop-abs-{seg}");
            let resolved_abs = resolve_absolute_scratch_dir(Path::new(&abs_str));
            prop_assert_eq!(
                resolved_abs.as_ref().map(WatchScratchDir::as_str),
                Ok(abs_str.as_str())
            );

            let empty_err = resolve_absolute_scratch_dir(Path::new(""));
            let is_empty_io = matches!(
                empty_err,
                Err(RunnerError::Io { operation: "absolutize scratch directory", .. })
            );
            prop_assert!(is_empty_io);

            let over = "a".repeat(4096);
            let over_err = resolve_absolute_scratch_dir(Path::new(&over));
            let is_over = matches!(
                over_err,
                Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
            );
            prop_assert!(is_over);

            let ctrl_err = resolve_absolute_scratch_dir(Path::new("bad\ndir"));
            let is_ctrl = matches!(
                ctrl_err,
                Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
            );
            prop_assert!(is_ctrl);
        }
    }
}

mod plan_round_robin_selection {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn preserves_counts_fairness_and_saturation_invariants(
            counts in prop::collection::vec(0usize..12, 0..=20),
            limit in 0usize..=80,
            sat_limit in 0usize..=8,
        ) {
            let sel = plan_round_robin_selection(&counts, limit);
            let expected_total: usize = counts.iter().copied().sum();
            let expected_taken = expected_total.min(limit);
            prop_assert_eq!(sel.total_printed, expected_total);
            prop_assert_eq!(sel.picks.len(), expected_taken);
            prop_assert_eq!(sel.omitted_count, expected_total - expected_taken);
            prop_assert_eq!(sel.taken_per_track.len(), counts.len());
            prop_assert_eq!(sel.taken_per_track.iter().copied().sum::<usize>(), expected_taken);

            // Every pick is valid and matches taken_per_track counts.
            let mut seen = vec![0usize; counts.len()];
            for &(t, fi) in &sel.picks {
                prop_assert!(t < counts.len());
                prop_assert_eq!(fi, seen[t]);
                seen[t] += 1;
            }
            prop_assert_eq!(seen, sel.taken_per_track.clone());

            // Round-robin fairness: no track gets >1 more than an earlier unexhausted track,
            // and no later track gets more than an earlier unexhausted track.
            for a in 0..counts.len() {
                prop_assert!(sel.taken_per_track[a] <= counts[a]);
                if sel.taken_per_track[a] < counts[a] {
                    for b in 0..counts.len() {
                        let slack = usize::from(b < a);
                        prop_assert!(sel.taken_per_track[b] <= sel.taken_per_track[a] + slack);
                    }
                }
            }

            // Saturation branch coverage & invariant when counts overflow usize::MAX.
            let sat = plan_round_robin_selection(&[usize::MAX, 2], sat_limit);
            prop_assert_eq!(sat.total_printed, usize::MAX);
            prop_assert_eq!(sat.picks.len(), sat_limit);
            prop_assert_eq!(sat.omitted_count, usize::MAX - sat_limit);
        }
    }
}

mod dst_failure_overflow {
    use super::*;

    mod format_summary_detail {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn formats_overflow_counts_tracks_and_optional_digest(
                recorded in 1usize..=64,
                omitted in 1usize..=50,
                track_count in 1usize..=6,
            ) {
                let omitted_tracks: Vec<String> =
                    (0..track_count).map(|idx| format!("track_{idx}")).collect();
                let overflow = DstFailureOverflow {
                    total_printed: recorded + omitted,
                    recorded,
                    omitted,
                    omitted_tracks: omitted_tracks.clone(),
                };
                let plain = overflow.format_summary_detail(None);
                let expected = format!(
                    "{} printed DST failures ({recorded} recorded, {omitted} omitted); omitted_tracks({track_count})={}",
                    recorded + omitted,
                    omitted_tracks.join(",")
                );
                prop_assert_eq!(plain, expected.clone());

                if let Ok(digest) = ArtifactDigest::sha256_from_bytes(expected.as_bytes()) {
                    let with_art = overflow.format_summary_detail(Some(&digest));
                    prop_assert_eq!(with_art, format!("{expected} artifact={}", digest.as_str()));
                }
            }
        }
    }
}

mod parse_dst_failures {
    use core::fmt::Write as _;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn counts_all_printed_failures_and_orders_zero_witness_tracks_first(
            counts in prop::collection::vec(1usize..=10, 0..=12),
            wide_extra in 1usize..=6,
        ) {
            let mut stdout = String::new();
            let mut dup_stderr = String::new();
            let mut expected_total = 0usize;
            for (t, &c) in counts.iter().enumerate() {
                for s in 0..c {
                    let line = format!(
                        "DST-FAILURE track=t{t} seed={s} trials=1 repeats=true replay=\"r\" error=E"
                    );
                    let _ = writeln!(stdout, "{line}");
                    if t == 0 && s == 0 {
                        let _ = writeln!(dup_stderr, "{line}");
                    }
                }
                expected_total += c;
            }
            stdout.push_str("non-failure noise line\n");

            let parsed = parse_dst_failures(&stdout, &dup_stderr);
            prop_assert_eq!(parsed.total_printed, expected_total);
            prop_assert_eq!(parsed.selected.len(), expected_total.min(MAX_PARSED_DST_FAILURES));

            // Every failing track gets >= 1 witness since counts.len() <= 12 <= 64.
            for t in 0..counts.len() {
                let name = format!("t{t}");
                prop_assert!(parsed.selected.iter().any(|w| w.track == name));
            }

            if expected_total <= MAX_PARSED_DST_FAILURES {
                prop_assert_eq!(parsed.overflow, None);
            } else {
                let overflow = parsed.overflow.as_ref();
                prop_assert!(overflow.is_some());
                if let Some(ov) = overflow {
                    prop_assert_eq!(ov.total_printed, expected_total);
                    prop_assert_eq!(ov.recorded, MAX_PARSED_DST_FAILURES);
                    prop_assert_eq!(ov.omitted, expected_total - MAX_PARSED_DST_FAILURES);
                    prop_assert!(!ov.omitted_tracks.is_empty());
                    // Every omitted track truly had fewer selected than printed, and vice versa.
                    for (t, &c) in counts.iter().enumerate() {
                        let name = format!("t{t}");
                        let sel_count = parsed.selected.iter().filter(|w| w.track == name).count();
                        prop_assert_eq!(ov.omitted_tracks.contains(&name), sel_count < c);
                    }
                }
            }

            // More than 64 distinct tracks: zero-witness tracks precede partially-omitted tracks.
            let total_tracks = MAX_PARSED_DST_FAILURES + wide_extra;
            let mut wide_out = String::new();
            for t in 0..total_tracks {
                let _ = writeln!(
                    wide_out,
                    "DST-FAILURE track=w{t} seed=0 trials=1 repeats=true replay=\"r\" error=E"
                );
                if t == 0 {
                    let _ = writeln!(
                        wide_out,
                        "DST-FAILURE track=w{t} seed=1 trials=1 repeats=true replay=\"r\" error=E"
                    );
                }
            }
            let wide = parse_dst_failures(&wide_out, "");
            prop_assert_eq!(wide.total_printed, total_tracks + 1);
            prop_assert_eq!(wide.selected.len(), MAX_PARSED_DST_FAILURES);
            if let Some(ov) = wide.overflow {
                let mut expected: Vec<String> =
                    (MAX_PARSED_DST_FAILURES..total_tracks).map(|t| format!("w{t}")).collect();
                expected.push("w0".to_owned());
                prop_assert_eq!(ov.omitted_tracks, expected);
            } else {
                prop_assert!(false, "expected overflow for >64 tracks");
            }
        }
    }
}

mod parse_dst_failure_records {
    use core::fmt::Write as _;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn returns_round_robin_capped_witnesses(
            tracks in 1usize..=10,
            per_track in 1usize..=10,
        ) {
            let mut out = String::new();
            for t in 0..tracks {
                for s in 0..per_track {
                    let _ = writeln!(
                        out,
                        "DST-FAILURE track=t{t} seed={s} trials=1 repeats=true replay=\"r\" error=E"
                    );
                }
            }
            let records = parse_dst_failure_records(&out, "");
            let expected_len = (tracks * per_track).min(MAX_PARSED_DST_FAILURES);
            prop_assert_eq!(records.len(), expected_len);
            for (t, rec) in records.iter().enumerate().take(tracks) {
                prop_assert_eq!(rec.track.as_str(), format!("t{t}"));
                prop_assert_eq!(rec.seed(), 0);
            }
        }
    }
}

mod seed_window_for_pass_signal {
    use super::*;

    proptest! {
        #[test]
        fn seed_window_attaches_only_at_final_signal_index(
            start_seed in 0_u64..=MAX_SEED_CURSOR,
            seed_count_raw in 1_u32..=100_000,
            signal_count in 0_usize..=16,
            extra_idx in 0_usize..=20,
            has_window in any::<bool>(),
        ) {
            let count = NonZeroU32::new(seed_count_raw)
                .and_then(|nz| SeedCount::try_new(nz).ok());
            let persisted = if has_window {
                count.and_then(|c| SeedWindow::try_new(start_seed, c))
            } else {
                None
            };

            // Explicit zero-batch boundary check.
            prop_assert_eq!(seed_window_for_pass_signal(extra_idx, 0, persisted), None);

            // Exhaustively verify every index in 0..=signal_count for the sampled batch length.
            for sig_idx in 0..=signal_count {
                let actual = seed_window_for_pass_signal(sig_idx, signal_count, persisted);
                let expected = if signal_count > 0 && sig_idx + 1 == signal_count {
                    persisted
                } else {
                    None
                };
                prop_assert_eq!(actual, expected);
            }

            // Out-of-bounds index check.
            let oob = signal_count.saturating_add(extra_idx);
            prop_assert_eq!(seed_window_for_pass_signal(oob, signal_count, persisted), None);
        }
    }
}

mod common_git_dir {
    use super::*;

    mod scratch_dir_key {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn yields_canonical_64_hex_and_distinguishes_repos(
                suffix_a in "[a-z0-9]{1,12}",
                suffix_b in "[a-z0-9]{1,12}",
                case_id in 0u32..500,
            ) {
                let dir = prop_temp_dir("common-key", case_id);
                let git_a = dir.join(format!("repo-a-{suffix_a}")).join(".git");
                let sub_a = dir.join(format!("repo-a-{suffix_a}")).join("sub");
                let git_b = dir.join(format!("repo-b-{suffix_b}")).join(".git");
                drop(fs::create_dir_all(&git_a));
                drop(fs::create_dir_all(&sub_a));
                drop(fs::create_dir_all(&git_b));

                if let (Ok(ca), Ok(ca_rel), Ok(cb), Ok(mock_a), Ok(mock_b)) = (
                    CommonGitDir::try_new(git_a.to_string_lossy().into_owned()),
                    CommonGitDir::try_new(sub_a.join("..").join(".git").to_string_lossy().into_owned()),
                    CommonGitDir::try_new(git_b.to_string_lossy().into_owned()),
                    CommonGitDir::try_new(format!("/nonexistent/a-{suffix_a}/.git")),
                    CommonGitDir::try_new(format!("/nonexistent/b-{suffix_b}/.git")),
                ) {
                    let ka = scratch_dir_key(&ca);
                    let ka_rel = scratch_dir_key(&ca_rel);
                    prop_assert_eq!(ka.len(), 64);
                    prop_assert!(ka.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
                    prop_assert_eq!(ka.as_str(), ka_rel.as_str());
                    prop_assert_ne!(ka, scratch_dir_key(&cb));
                    prop_assert_eq!(scratch_dir_key(&mock_a).len(), 64);
                    prop_assert_ne!(scratch_dir_key(&mock_a), scratch_dir_key(&mock_b));
                }
                drop(fs::remove_dir_all(&dir));
            }
        }
    }

    mod default_scratch_dir_under {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn derives_under_root_and_rejects_invalid_root(
                root_name in "[a-z0-9_-]{1,16}",
                repo_slug in "[a-z0-9]{1,12}",
            ) {
                if let Ok(common) = CommonGitDir::try_new(format!("/mock/{repo_slug}/.git")) {
                    let key = scratch_dir_key(&common);
                    let derived = default_scratch_dir_under(&common, Path::new("/tmp"), &root_name);
                    prop_assert_eq!(
                        derived.ok().map(|d| d.as_str().to_owned()),
                        Some(format!("/tmp/{root_name}/{key}"))
                    );
                    prop_assert!(
                        default_scratch_dir_under(&common, Path::new("bad\nroot"), &root_name).is_err()
                    );
                }
            }
        }
    }

    mod default_watch_scratch_dir {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn derives_under_watch_root_and_rejects_invalid_root(
                repo_slug in "[a-z0-9]{1,12}",
            ) {
                if let Ok(common) = CommonGitDir::try_new(format!("/mock/{repo_slug}/.git")) {
                    let key = scratch_dir_key(&common);
                    let derived = default_watch_scratch_dir(&common, Path::new("/tmp"));
                    prop_assert_eq!(
                        derived.ok().map(|d| d.as_str().to_owned()),
                        Some(format!("/tmp/{WATCH_SCRATCH_ROOT_DIR_NAME}/{key}"))
                    );
                    prop_assert!(default_watch_scratch_dir(&common, Path::new("bad\nroot")).is_err());
                }
            }
        }
    }
}

mod locked_watch_scratch_dir {
    use super::*;

    mod acquire {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn enforces_exclusive_lock_and_fs_error_paths(case_id in 0u32..500) {
                let dir = prop_temp_dir("lock-acq", case_id);
                let sc_path = dir.join("scratch");
                if let Ok(sc) = WatchScratchDir::try_new(sc_path.to_string_lossy().into_owned()) {
                    let first = LockedWatchScratchDir::acquire(sc.clone());
                    prop_assert!(first.is_ok());
                    if let Ok(held) = first {
                        prop_assert_eq!(held.path(), sc_path.as_path());
                        let second = LockedWatchScratchDir::acquire(sc.clone());
                        let is_locked = matches!(
                            second,
                            Err(RunnerError::ScratchDirLocked { ref scratch_dir, .. }) if scratch_dir == sc.as_str()
                        );
                        prop_assert!(is_locked);
                        if let Err(err) = second {
                            prop_assert!(err.to_string().contains("already locked"));
                        }
                        drop(held);
                    }
                    let reacquired = LockedWatchScratchDir::acquire(sc);
                    prop_assert!(reacquired.is_ok());
                    drop(reacquired);
                }

                let blocker = dir.join("blk");
                drop(fs::write(&blocker, "x"));
                if let Ok(blk_sc) = WatchScratchDir::try_new(blocker.to_string_lossy().into_owned()) {
                    let is_create_err = matches!(
                        LockedWatchScratchDir::acquire(blk_sc),
                        Err(RunnerError::Io { operation: "create watch scratch directory", .. })
                    );
                    prop_assert!(is_create_err);
                }

                let bad_lock = dir.join("bad-lock");
                drop(fs::create_dir_all(bad_lock.join(WATCH_SCRATCH_LOCK_FILE_NAME)));
                if let Ok(bl_sc) = WatchScratchDir::try_new(bad_lock.to_string_lossy().into_owned()) {
                    let is_open_err = matches!(
                        LockedWatchScratchDir::acquire(bl_sc),
                        Err(RunnerError::Io { operation: "open watch scratch lock", .. })
                    );
                    prop_assert!(is_open_err);
                }

                drop(fs::remove_dir_all(&dir));
            }
        }
    }

    mod path {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn matches_acquired_directory(case_id in 0u32..500) {
                let dir = prop_temp_dir("lock-path", case_id);
                let sc_path = dir.join("s");
                if let Ok(sc) = WatchScratchDir::try_new(sc_path.to_string_lossy().into_owned())
                    && let Ok(locked) = LockedWatchScratchDir::acquire(sc)
                {
                    prop_assert_eq!(locked.path(), sc_path.as_path());
                    drop(locked);
                }
                drop(fs::remove_dir_all(&dir));
            }
        }
    }

    mod cleanup_stale_worktrees {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn cleans_watch_prefixes_and_reports_read_dir_errors(
                stale_count in 0u8..=2,
                case_id in 0u32..500,
            ) {
                let dir = prop_temp_dir("lock-clean", case_id);
                let sc_path = dir.join("s");
                if let (Ok(sc), Ok(repo)) = (
                    WatchScratchDir::try_new(sc_path.to_string_lossy().into_owned()),
                    WatchRepoPath::try_new(".".to_owned()),
                ) && let Ok(locked) = LockedWatchScratchDir::acquire(sc)
                {
                    let keep = sc_path.join("unrelated");
                    drop(fs::create_dir_all(&keep));
                    for idx in 0..stale_count {
                        drop(fs::create_dir_all(
                            sc_path.join(format!("{WATCH_WORKTREE_PREFIX}{idx}")),
                        ));
                        drop(fs::create_dir_all(
                            sc_path.join(format!("{WATCH_TARGET_PREFIX}{idx}")),
                        ));
                    }
                    let clock = Arc::new(ManualClock::new());
                    let mut runner = PropWatchRunner::new(Arc::clone(&clock));
                    for _ in 0..stale_count {
                        runner.push_ok("");
                    }
                    if stale_count > 0 {
                        runner.push_ok("");
                    }
                    let cleaned = locked.cleanup_stale_worktrees(
                        &mut runner,
                        &repo,
                        CliTimeoutSecs::const_new::<5>(),
                    );
                    prop_assert_eq!(cleaned, u32::from(stale_count));
                    prop_assert!(keep.is_dir());
                    prop_assert!(sc_path.join(WATCH_SCRATCH_LOCK_FILE_NAME).is_file());

                    drop(fs::remove_dir_all(&sc_path));
                    let cleaned_missing = locked.cleanup_stale_worktrees(
                        &mut runner,
                        &repo,
                        CliTimeoutSecs::const_new::<5>(),
                    );
                    prop_assert_eq!(cleaned_missing, 0);
                    drop(locked);
                }
                drop(fs::remove_dir_all(&dir));
            }
        }
    }

    mod into_scratch_dir {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn releases_lock_and_preserves_dir(case_id in 0u32..500) {
                let dir = prop_temp_dir("lock-into", case_id);
                let sc_path = dir.join("s");
                if let Ok(sc) = WatchScratchDir::try_new(sc_path.to_string_lossy().into_owned())
                    && let Ok(locked) = LockedWatchScratchDir::acquire(sc.clone())
                {
                    let out = locked.into_scratch_dir();
                    prop_assert_eq!(&out, &sc);
                    let again = LockedWatchScratchDir::acquire(out);
                    prop_assert!(again.is_ok());
                    drop(again);
                }
                drop(fs::remove_dir_all(&dir));
            }
        }
    }
}

mod execute_watch_dyn_with_cargo {
    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn repairs_torn_logs_and_enforces_setup_and_cleanup_invariants(
            cut_offset in 1usize..60,
            case_id in 0u32..10_000,
        ) {
            let dir = prop_temp_dir("rti-exec-watch-dyn", case_id);
            let scratch = dir.join("scratch");
            let log = dir.join("signals.jsonl");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);

            if let Some(opts) = build_opts(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok(),
                SignalLogPath::try_new(log.to_string_lossy().into_owned()).ok(),
                WatchMaxPasses::const_new::<1>(),
                WatchCycleLimit::Once,
            ) {
                let mut r_bad = PropWatchRunner::new(Arc::clone(&clock));
                let is_bad_cargo = matches!(
                    execute_watch_dyn_with_cargo(&opts, &mut r_bad, &clock, &temp_id, &drain, &interrupt, ""),
                    Err(RunnerError::InvalidConfig { field: "watch_command", .. })
                );
                prop_assert!(is_bad_cargo);

                let mut opts_no_scratch = opts.clone();
                opts_no_scratch.scratch_dir = None;
                let huge_temp = ManualTempIdPort::new(PathBuf::from("x".repeat(4100)), NonZeroU32::MIN);
                r_bad.push_ok(".git\n");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts_no_scratch,
                        &mut r_bad,
                        &clock,
                        &huge_temp,
                        &drain,
                        &interrupt,
                        "cargo",
                    )
                    .is_err()
                );

                let mut opts_no_log = opts.clone();
                opts_no_log.signal_log_path = None;
                let mut r_no_git = PropWatchRunner::new(Arc::clone(&clock));
                r_no_git.push_fail(128, "no git");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts_no_log,
                        &mut r_no_git,
                        &clock,
                        &temp_id,
                        &drain,
                        &interrupt,
                        "cargo",
                    )
                    .is_err()
                );

                drop(fs::write(&log, "{bad}\n"));
                prop_assert!(
                    execute_watch_dyn_with_cargo(&opts, &mut r_bad, &clock, &temp_id, &drain, &interrupt, "cargo")
                        .is_err()
                );

                let bad_scratch = dir.join("scratch-blocker");
                drop(fs::write(&bad_scratch, b"x"));
                if let Ok(bs) = WatchScratchDir::try_new(bad_scratch.to_string_lossy().into_owned()) {
                    let mut opts_bs = opts.clone();
                    opts_bs.scratch_dir = Some(bs);
                    drop(fs::write(&log, LOG));
                    prop_assert!(
                        execute_watch_dyn_with_cargo(
                            &opts_bs,
                            &mut r_bad,
                            &clock,
                            &temp_id,
                            &drain,
                            &interrupt,
                            "cargo",
                        )
                        .is_err()
                    );
                }

                let first_line = LOG.lines().next().unwrap_or("");
                let second_line = LOG.lines().nth(1).unwrap_or("");
                let foreign = first_line
                    .replacen("\"producer\":7", "\"producer\":1", 1)
                    .replacen("\"seq\":1", "\"seq\":5", 1);
                let cut = cut_offset.min(second_line.len());
                drop(fs::write(&log, format!("{foreign}\n{first_line}\n{}", &second_line[..cut])));

                let mut r_ok = PropWatchRunner::new(Arc::clone(&clock));
                r_ok.push_ok(&format!("{OID_1}\n"));
                r_ok.push_wt_add();
                r_ok.push_ok("verify ok");
                r_ok.push_ok("");
                r_ok.push_ok("");
                let rep = execute_watch_dyn_with_cargo(
                    &opts,
                    &mut r_ok,
                    &clock,
                    &temp_id,
                    &drain,
                    &interrupt,
                    "cargo",
                );
                prop_assert!(rep.is_ok());
                if let Ok(report) = rep {
                    prop_assert_eq!(report.stop_reason, WatchStopReason::CompletedOnce);
                    prop_assert_eq!(report.signals_emitted, 1);
                    prop_assert_eq!(report.passes[0].event_id.map(|id| *id.seq()), Some(2));
                }

                let mut r_err = PropWatchRunner::new(Arc::clone(&clock));
                r_err.push_fail(128, "rev failed");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts,
                        &mut r_err,
                        &clock,
                        &temp_id,
                        &drain,
                        &interrupt,
                        "cargo",
                    )
                    .is_err()
                );
            }
            drop(fs::remove_dir_all(&dir));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn covers_resolution_locking_hydration_and_cleanup_paths(
            explicit_scratch in any::<bool>(),
            explicit_log in any::<bool>(),
            seed_other_producer in any::<bool>(),
            case_id in 0u32..500,
        ) {
            let dir = prop_temp_dir("dyn-cargo", case_id);
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);
            let common_git = dir.join("common-git");
            drop(fs::create_dir_all(&common_git));
            let common_str = common_git.to_string_lossy().into_owned();

            // Invalid cargo_bin
            if let Some(opts) = build_opts(
                None,
                None,
                WatchMaxPasses::const_new::<1>(),
                WatchCycleLimit::Once,
            ) {
                let mut r_bad = PropWatchRunner::new(Arc::clone(&clock));
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts, &mut r_bad, &clock, &temp_id, &drain, &interrupt, ""
                    )
                    .is_err()
                );
                // Bad common git dir, bad temp dir, oversized common git dir
                r_bad.push_ok("  \n");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts, &mut r_bad, &clock, &temp_id, &drain, &interrupt, "cargo"
                    )
                    .is_err()
                );
                let bad_temp = ManualTempIdPort::new(PathBuf::from("bad\ntemp"), NonZeroU32::MIN);
                r_bad.push_ok(".git\n");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts, &mut r_bad, &clock, &bad_temp, &drain, &interrupt, "cargo"
                    )
                    .is_err()
                );
                if let Ok(long_repo) = WatchRepoPath::try_new("r".repeat(4080)) {
                    let mut lo = opts;
                    lo.repo_path = long_repo;
                    r_bad.push_ok(&"g".repeat(12));
                    prop_assert!(
                        execute_watch_dyn_with_cargo(
                            &lo, &mut r_bad, &clock, &temp_id, &drain, &interrupt, "cargo"
                        )
                        .is_err()
                    );
                }
            }

            let exp_sc = WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()).ok();
            let exp_log = SignalLogPath::try_new(dir.join("sig.jsonl").to_string_lossy().into_owned()).ok();

            if let Some(opts) = build_opts(
                if explicit_scratch { exp_sc.clone() } else { None },
                if explicit_log { exp_log.clone() } else { None },
                WatchMaxPasses::const_new::<1>(),
                WatchCycleLimit::Once,
            ) {
                if let Some(ref lp) = exp_log
                    && explicit_log
                {
                    let line = include_str!(
                        "../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl"
                    )
                    .lines()
                    .next()
                    .unwrap_or("");
                    let seeded = if seed_other_producer {
                        line.replacen("\"producer\":7", "\"producer\":9", 1)
                    } else {
                        line.to_owned()
                    };
                    drop(fs::write(lp.as_str(), format!("{seeded}\n")));
                }

                let mut runner = PropWatchRunner::new(Arc::clone(&clock));
                if !explicit_scratch || !explicit_log {
                    runner.push_ok(&format!("{common_str}\n"));
                }
                runner.push_ok(&format!("{OID_1}\n"));
                runner.push_wt_add();
                runner.push_ok("");
                runner.push_ok("");
                runner.push_ok("");

                let rep = execute_watch_dyn_with_cargo(
                    &opts, &mut runner, &clock, &temp_id, &drain, &interrupt, "cargo",
                );
                prop_assert!(rep.is_ok());
                if let Ok(report) = rep {
                    prop_assert_eq!(report.stop_reason, WatchStopReason::CompletedOnce);
                    prop_assert_eq!(report.signals_emitted, 1);
                    prop_assert_eq!(report.cleaned_worktrees, 1);
                    if explicit_log
                        && let Some(ref lp) = exp_log
                        && let Ok((replayed, _)) = load_signal_log(Path::new(lp.as_str()))
                        && let Some(last) = replayed.last()
                    {
                        let expected_seq = if seed_other_producer { 1 } else { 2 };
                        prop_assert_eq!(*last.event_id.producer(), WATCH_PRODUCER_ID);
                        prop_assert_eq!(*last.event_id.seq(), expected_seq);
                    }
                }
            }

            // Relative explicit scratch dir whose absolutized path exceeds WatchScratchDir bounds fails closed.
            if let Ok(over_rel_sc) = WatchScratchDir::try_new("a".repeat(4095))
                && let Some(over_opts) = build_opts(
                    Some(over_rel_sc),
                    exp_log.clone(),
                    WatchMaxPasses::const_new::<1>(),
                    WatchCycleLimit::Once,
                )
            {
                let mut r_over = PropWatchRunner::new(Arc::clone(&clock));
                let is_over = matches!(
                    execute_watch_dyn_with_cargo(
                        &over_opts, &mut r_over, &clock, &temp_id, &drain, &interrupt, "cargo"
                    ),
                    Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
                );
                prop_assert!(is_over);
            }

            // Lock contention, corrupt log, and loop error paths on (Some, Some).
            if let Some(opts) = build_opts(
                exp_sc.clone(),
                exp_log.clone(),
                WatchMaxPasses::const_new::<1>(),
                WatchCycleLimit::Once,
            ) {
                if let Some(ref sc) = exp_sc
                    && let Ok(held) = LockedWatchScratchDir::acquire(sc.clone())
                {
                    let mut r = PropWatchRunner::new(Arc::clone(&clock));
                    let is_locked = matches!(
                        execute_watch_dyn_with_cargo(
                            &opts, &mut r, &clock, &temp_id, &drain, &interrupt, "cargo"
                        ),
                        Err(RunnerError::ScratchDirLocked { .. })
                    );
                    prop_assert!(is_locked);
                    drop(held);
                }
                if let Some(ref lp) = exp_log {
                    drop(fs::write(lp.as_str(), "{bad}\n"));
                    let mut r = PropWatchRunner::new(Arc::clone(&clock));
                    prop_assert!(
                        execute_watch_dyn_with_cargo(
                            &opts, &mut r, &clock, &temp_id, &drain, &interrupt, "cargo"
                        )
                        .is_err()
                    );
                    drop(fs::remove_file(lp.as_str()));
                }
                let mut r_loop_err = PropWatchRunner::new(Arc::clone(&clock));
                r_loop_err.push_fail(128, "rev fail");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts, &mut r_loop_err, &clock, &temp_id, &drain, &interrupt, "cargo"
                    )
                    .is_err()
                );
            }

            drop(fs::remove_dir_all(&dir));
        }

        #[test]
        fn restarts_over_shared_log_with_monotonic_watch_event_ids(
            watch_babl_seq in 2u64..100,
            case in any::<u32>(),
        ) {
            use symbiote_babl::{HumanRulingPayload, HumanVerdict, RationaleText, SignalEvent};
            use symbiote_babl_runner::babl_f::BABLF_HUMAN_RULING_PRODUCER_ID;
            use symbiote_runtime::encode_babl_signal_record;

            let dir = prop_temp_dir("dyn-cargo-shared", case);
            let log_file = dir.join("signals.jsonl");
            let scratch = dir.join("scratch");
            let opts = build_opts(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok(),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok(),
                WatchMaxPasses::const_new::<1>(),
                WatchCycleLimit::Once,
            );
            let clock = Arc::new(ManualClock::new());
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let interrupt = AtomicBool::new(false);
            let mut runner = PropWatchRunner::new(Arc::clone(&clock));

            if let Some(opts) = opts {
                let v2_watch = include_str!(
                    "../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl"
                );
                if let Some(first_line) = v2_watch.lines().next()
                    && let Ok((first_recs, mut causal)) = parse_and_replay_signal_log(first_line)
                    && let (Ok(ruling_id), Ok(watch_babl_id), Ok(oid2), Ok(rat), Ok(sum), Ok(parents)) = (
                        EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 1),
                        EventId::try_new(WATCH_PRODUCER_ID, watch_babl_seq),
                        GitOid::try_new(OID_2),
                        RationaleText::try_new("prop ruled".to_owned()),
                        SignalSummary::try_new("prop watch babl".to_owned()),
                        CausalParents::try_new(vec![first_recs[0].event_id]),
                    )
                    && let Ok(ruling_ev) = SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::HumanRuling,
                        stratum: WorkStratum::L2,
                        status: ClaimStatus::Rejected,
                        commit_oid: first_recs[0].event.commit_oid().clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: parents,
                        body: SignalBody::HumanRuling(HumanRulingPayload {
                            target_event: first_recs[0].event_id,
                            verdict: HumanVerdict::Rejected,
                            rationale: rat,
                            trade_off: None,
                            rule_transitions: None,
                        }),
                    })
                    && let Ok(ruling_acc) = causal.admit(ruling_id, ruling_ev)
                    && let Ok(watch_babl_ev) = parse_signal_event_params(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::StaticVerify,
                        stratum: WorkStratum::L3,
                        status: ClaimStatus::Observed,
                        commit_oid: oid2,
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: SignalBody::Observation(ObservationPayload {
                            summary: sum,
                            target_layer: Some(PreventionLayer::DeterministicTool),
                            witness: None,
                        }),
                    })
                    && let Ok(watch_babl_acc) = causal.admit(watch_babl_id, watch_babl_ev)
                {
                    let seed = format!(
                        "{first_line}\n{}\n{}\n",
                        encode_babl_signal_record(&ruling_acc),
                        encode_babl_signal_record(&watch_babl_acc),
                    );
                    prop_assert!(fs::write(&log_file, seed).is_ok());

                    runner.push_ok(&format!("{OID_1}\n"));
                    runner.push_wt_add();
                    runner.push_ok("");
                    runner.push_ok("");
                    runner.push_ok("");
                    let report = execute_watch_dyn_with_cargo(
                        &opts,
                        &mut runner,
                        &*clock,
                        &ids,
                        &wait,
                        &interrupt,
                        "cargo",
                    );
                    prop_assert!(report.is_ok());
                    if let Ok(rep) = report {
                        prop_assert_eq!(rep.signals_emitted, 1);
                        prop_assert_eq!(
                            rep.passes[0].event_id,
                            EventId::try_new(WATCH_PRODUCER_ID, watch_babl_seq + 1).ok()
                        );
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }

        #[test]
        fn fails_closed_on_invalid_cargo_paths_and_loop_errors(case in any::<u32>()) {
            let dir = prop_temp_dir("dyn-cargo-errs", case);
            let log_file = dir.join("signals.jsonl");
            let scratch = dir.join("scratch");
            let opts = build_opts(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok(),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok(),
                WatchMaxPasses::const_new::<1>(),
                WatchCycleLimit::Once,
            );
            let clock = Arc::new(ManualClock::new());
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let interrupt = AtomicBool::new(false);
            let mut runner = PropWatchRunner::new(Arc::clone(&clock));

            if let Some(opts) = opts {
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts, &mut runner, &*clock, &ids, &wait, &interrupt, ""
                    )
                    .is_err()
                );

                let mut dir_log_opts = opts.clone();
                dir_log_opts.signal_log_path =
                    SignalLogPath::try_new(dir.to_string_lossy().into_owned()).ok();
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &dir_log_opts, &mut runner, &*clock, &ids, &wait, &interrupt, "cargo"
                    )
                    .is_err()
                );

                let mut fail_runner = PropWatchRunner::new(Arc::clone(&clock));
                fail_runner.push_fail(128, "fatal");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &opts, &mut fail_runner, &*clock, &ids, &wait, &interrupt, "cargo"
                    )
                    .is_err()
                );

                let mut none_log = opts.clone();
                none_log.signal_log_path = None;
                let mut git_fail = PropWatchRunner::new(Arc::clone(&clock));
                git_fail.push_fail(128, "not a repo");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &none_log, &mut git_fail, &*clock, &ids, &wait, &interrupt, "cargo"
                    )
                    .is_err()
                );

                let mut none_scratch = opts.clone();
                none_scratch.scratch_dir = None;
                let bad_ids = ManualTempIdPort::new(PathBuf::from("bad\nroot"), NonZeroU32::MIN);
                runner.push_ok(".git\n");
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &none_scratch, &mut runner, &*clock, &bad_ids, &wait, &interrupt, "cargo"
                    )
                    .is_err()
                );

                let blocker = dir.join("scratch-file");
                prop_assert!(fs::write(&blocker, "x").is_ok());
                let mut bad_scratch = opts;
                bad_scratch.scratch_dir =
                    WatchScratchDir::try_new(blocker.to_string_lossy().into_owned()).ok();
                prop_assert!(
                    execute_watch_dyn_with_cargo(
                        &bad_scratch, &mut runner, &*clock, &ids, &wait, &interrupt, "cargo"
                    )
                    .is_err()
                );
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod map_watch_scratch_lock_error {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn classifies_would_block_vs_os_io_error(
            dir in "/tmp/[a-z0-9_-]{1,16}",
            msg in "[a-z0-9 _-]{1,16}",
        ) {
            let locked = map_watch_scratch_lock_error(&dir, fs::TryLockError::WouldBlock);
            prop_assert_eq!(locked.clone(), RunnerError::ScratchDirLocked { scratch_dir: dir.clone() });
            prop_assert!(locked.to_string().contains(&dir));

            let io_err = map_watch_scratch_lock_error(
                &dir,
                fs::TryLockError::Error(io::Error::other(msg.clone())),
            );
            let is_io = matches!(
                io_err,
                RunnerError::Io { operation: "lock watch scratch directory", ref detail }
                    if detail.contains(&msg)
            );
            prop_assert!(is_io);
        }
    }
}

mod parse_and_replay_signal_log {
    use symbiote_babl::{HumanRulingPayload, HumanVerdict, RationaleText, SignalEvent};
    use symbiote_babl_runner::babl_f::{
        BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, BABLF_HUMAN_RULING_PRODUCER_ID,
    };
    use symbiote_runtime::encode_babl_signal_record;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn replays_mixed_formats_and_rejects_bad_depth_or_malformed_lines(
            ruling_seq in 1u64..1000,
            bad_depth in 3u16..20,
        ) {
            let v1_watch = include_str!(
                "../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl"
            );
            if let Ok((v1_recs, mut causal)) = parse_and_replay_signal_log(v1_watch)
                && let (Ok(oid), Ok(ruling_id), Ok(rationale), Ok(parents)) = (
                    GitOid::try_new(OID_1),
                    EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, ruling_seq),
                    RationaleText::try_new("prop ruling".to_owned()),
                    CausalParents::try_new(vec![v1_recs[0].event_id]),
                )
                && let Ok(ruling_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::HumanRuling,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Rejected,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: parents,
                    body: SignalBody::HumanRuling(HumanRulingPayload {
                        target_event: v1_recs[0].event_id,
                        verdict: HumanVerdict::Rejected,
                        rationale,
                        trade_off: None,
                        rule_transitions: None,
                    }),
                })
                && let Ok(ruling_acc) = causal.admit(ruling_id, ruling_ev)
                && let Ok(summary) = SignalSummary::try_new("prop review".to_owned())
                && let Ok(review_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::CrossReview,
                    stratum: WorkStratum::L3,
                    status: ClaimStatus::Observed,
                    commit_oid: oid,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Observation(ObservationPayload {
                        summary,
                        target_layer: Some(PreventionLayer::Guidance),
                        witness: None,
                    }),
                })
                && let Ok(review_line) = serde_json::to_string(&review_ev)
            {
                let ruling_line = encode_babl_signal_record(&ruling_acc);
                let mixed = format!("\n{v1_watch}\n{ruling_line}\n{review_line}\n");
                let replayed = parse_and_replay_signal_log(&mixed);
                prop_assert!(replayed.is_ok());
                if let Ok((watch_recs, log)) = replayed {
                    prop_assert_eq!(watch_recs.len(), 2);
                    prop_assert_eq!(log.len(), 4);
                    prop_assert_eq!(
                        log.effective_status(v1_recs[0].event_id),
                        Some(ClaimStatus::Rejected)
                    );
                    if let Ok(imp_id) =
                        EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 1)
                    {
                        prop_assert!(log.get(imp_id).is_some());
                    }
                }

                let tampered =
                    ruling_line.replacen("\"depth\":1", &format!("\"depth\":{bad_depth}"), 1);
                prop_assert_ne!(&tampered, &ruling_line);
                let bad_depth_input = format!("{v1_watch}\n{tampered}\n");
                let bad_json_input = format!("{v1_watch}\n{{\"bad\":true}}\n");
                prop_assert!(parse_and_replay_signal_log(&bad_depth_input).is_err());
                prop_assert!(parse_and_replay_signal_log(&bad_json_input).is_err());
            }
        }
    }
}

mod run_git_command_with_program {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn returns_stdout_or_fails_closed_for_invalid_program_io_and_nonzero(
            exit_code in 1u8..=255u8,
            payload in "[a-z0-9_-]{1,16}",
        ) {
            let clock = Arc::new(ManualClock::new());
            let mut runner = PropWatchRunner::new(Arc::clone(&clock));
            let timeout = CliTimeoutSecs::const_new::<5>();
            if let Ok(repo) = WatchRepoPath::try_new("/tmp/repo".to_owned()) {
                runner.push_ok(&payload);
                prop_assert_eq!(
                    run_git_command_with_program(
                        &mut runner,
                        "git",
                        &repo,
                        vec!["status".to_owned()],
                        timeout,
                    )
                    .ok(),
                    Some(payload.clone())
                );

                prop_assert!(
                    run_git_command_with_program(&mut runner, "", &repo, vec![], timeout).is_err()
                );

                runner.steps.push_back(PropStep::TimedOut(timeout));
                prop_assert!(
                    run_git_command_with_program(&mut runner, "git", &repo, vec![], timeout).is_err()
                );

                runner.push_fail(exit_code, &payload);
                let err = run_git_command_with_program(&mut runner, "git", &repo, vec![], timeout);
                prop_assert!(err.is_err());
                if let Err(e) = err {
                    prop_assert!(e.to_string().contains(&payload));
                }
            }
        }
    }
}

mod format_pass_summary {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn always_produces_valid_printable_ascii_signal_summary_without_splitting_escapes(
            pass_idx in 0usize..4,
            outcome_idx in 0usize..5,
            detail in prop_oneof![
                Just(None),
                Just(Some(String::from(" \x07\t\n\u{85} "))),
                any::<String>().prop_map(Some),
                (400usize..=460, prop::sample::select(vec!['a', ' ', 'é', '─', '😀']))
                    .prop_map(|(n, ch)| Some(format!("{}{ch}Z", "a".repeat(n)))),
            ],
        ) {
            let passes = [
                WatchPassKind::StaticVerify,
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ];
            let outcomes = [
                WatchPassOutcome::Passed,
                WatchPassOutcome::OracleFailed,
                WatchPassOutcome::HarnessFailed,
                WatchPassOutcome::TimedOut,
                WatchPassOutcome::Preempted,
            ];
            let pass = passes[pass_idx];
            let outcome = outcomes[outcome_idx];
            if let Ok(oid) = GitOid::try_new(OID_1) {
                let summary = format_pass_summary(pass, outcome, &oid, detail.as_deref());
                let text = summary.as_str();
                let prefix = format!(
                    "sym watch {} {} on commit {}",
                    pass.as_str(),
                    outcome.as_str(),
                    &oid.as_str()[..12]
                );
                let prefix_colon = format!("{prefix}: ");
                prop_assert!(!text.is_empty() && text.len() <= MAX_SIGNAL_SUMMARY_BYTES);
                prop_assert!(text.bytes().all(|b| (0x20..=0x7E).contains(&b)));
                prop_assert!(!text.starts_with(' ') && !text.ends_with(' '));
                prop_assert!(text.starts_with(&prefix));
                let trimmed = detail.as_deref().map(|s| s.trim_matches(|ch: char| ch == ' ' || ch.is_control()));
                if trimmed.is_some_and(|s| !s.is_empty()) {
                    prop_assert!(text.starts_with(&prefix_colon));
                } else {
                    prop_assert_eq!(text, prefix.as_str());
                }
                prop_assert_eq!(SignalSummary::try_new(text.to_owned()), Ok(summary));
            }
        }
    }
}

mod parse_dst_failure_line {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn maps_embedded_controls_to_spaces_and_validates_fields(
            seed in 0u64..10_000,
            window_seeds in 1u32..=100,
            trials in 1u8..=16,
            repeats in any::<bool>(),
            error_raw in prop_oneof![
                Just(String::from("left\u{85}right")),
                Just(String::from("\u{85}\tleft\x07right\u{9f}")),
                Just(String::from("\x07\u{85} ")),
                "[a-z0-9 é─\x07\t\u{85}\u{9f}]{1,24}",
            ],
        ) {
            let expected_error: String = error_raw
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let expected_error = expected_error.trim_ascii().to_owned();

            let single_line = format!(
                "DST-FAILURE track=power_loss seed={seed} trials={trials} repeats={repeats} \
                 replay=\"cargo xtask dst --start-seed {seed}\" error={error_raw}"
            );
            let parsed_single = parse_dst_failure_line(&single_line);
            if expected_error.is_empty() {
                prop_assert_eq!(parsed_single, None);
            } else {
                prop_assert!(parsed_single.is_some());
                if let Some(witness) = parsed_single {
                    prop_assert_eq!(witness.track, "power_loss");
                    prop_assert_eq!(witness.scope, DstFailureScope::SingleSeed { seed, repeats });
                    prop_assert_eq!(witness.trials.get(), trials);
                    prop_assert_eq!(
                        witness.replay,
                        format!("cargo xtask dst --start-seed {seed}")
                    );
                    prop_assert_eq!(witness.error, expected_error);
                }
            }

            let window_line = format!(
                "  DST-FAILURE track=continuous_sweep start_seed={seed} seeds={window_seeds} \
                 trials={trials} replay=\"cargo xtask dst\" error=left\u{85}right  "
            );
            let parsed_window = parse_dst_failure_line(&window_line);
            prop_assert!(parsed_window.is_some());
            if let Some(witness) = parsed_window {
                prop_assert_eq!(witness.track, "continuous_sweep");
                prop_assert_eq!(
                    witness.scope,
                    DstFailureScope::WholeWindow {
                        start_seed: seed,
                        seeds: NonZeroU32::new(window_seeds).unwrap_or(NonZeroU32::MIN),
                    }
                );
                prop_assert_eq!(witness.trials.get(), trials);
                prop_assert_eq!(witness.replay, "cargo xtask dst");
                prop_assert_eq!(witness.error, "left right");
            }

            for bad in [
                "Compiling",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true error=E",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"open error=E",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\" \" error=E",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\x07\" error=E",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\" nope",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\" error=\x07",
                "DST-FAILURE track=t seed=1 trials=1 repeats=true replay=\"x\" error=\u{85}",
                "DST-FAILURE bad seed=1 trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track= seed=1 trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track=t\x07 seed=1 trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track=t seed=x trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track=t start_seed=x seeds=1 trials=1 replay=\"x\" error=E",
                "DST-FAILURE track=t start_seed=1 seeds=0 trials=1 replay=\"x\" error=E",
                "DST-FAILURE track=t seed=1 trials=0 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track=t seed=1 trials=1 repeats=x replay=\"x\" error=E",
                "DST-FAILURE track=t k=v seed=1 trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track=t seed=1 start_seed=1 seeds=1 trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE seed=1 trials=1 repeats=true replay=\"x\" error=E",
                "DST-FAILURE track=t seed=1 repeats=true replay=\"x\" error=E",
            ] {
                prop_assert_eq!(parse_dst_failure_line(bad), None);
            }
        }
    }
}

mod plan_cycle_passes {
    use super::*;

    const EXPECTED_MAX_WATCH_PROBE_CADENCE: u16 = 10_000;
    const EXPECTED_MAX_SEED_CURSOR: u64 = 1_000_000_000;
    const EXPECTED_MAX_CONSECUTIVE_HARNESS_FAILURES: u8 = 3;

    fn max_passes_strategy() -> impl Strategy<Value = WatchMaxPasses> {
        prop_oneof![
            Just(WatchMaxPasses::const_new::<1>()),
            Just(WatchMaxPasses::const_new::<2>()),
            Just(WatchMaxPasses::const_new::<3>()),
            Just(WatchMaxPasses::const_new::<4>()),
        ]
    }

    fn cadence_strategy() -> impl Strategy<Value = Option<u16>> {
        prop_oneof![
            2 => Just(None),
            3 => (1u16..=4).prop_map(Some),
            2 => (9_999u16..=EXPECTED_MAX_WATCH_PROBE_CADENCE).prop_map(Some),
            2 => (1u16..=EXPECTED_MAX_WATCH_PROBE_CADENCE).prop_map(Some),
        ]
    }

    fn cadences_and_windows_strategy() -> impl Strategy<Value = (Option<u16>, Option<u16>, u32)> {
        (cadence_strategy(), cadence_strategy()).prop_flat_map(|(cov, mutants)| {
            let cov_due = cov.map(|c| u32::from(c) - 1);
            let mutants_due = mutants.map(|c| u32::from(c) - 1);
            let window_strategy = match (cov_due, mutants_due) {
                (Some(cd), Some(md)) => prop_oneof![
                    2 => Just(cd),
                    2 => Just(md),
                    2 => 0u32..=6,
                    1 => 9_998u32..=10_000,
                    1 => Just(u32::MAX),
                ]
                .boxed(),
                (Some(due), None) | (None, Some(due)) => prop_oneof![
                    3 => Just(due),
                    2 => 0u32..=6,
                    1 => 9_998u32..=10_000,
                    1 => Just(u32::MAX),
                ]
                .boxed(),
                (None, None) => prop_oneof![
                    3 => 0u32..=6,
                    1 => 9_998u32..=10_000,
                    1 => Just(u32::MAX),
                ]
                .boxed(),
            };
            (Just(cov), Just(mutants), window_strategy)
        })
    }

    fn build_cadence(raw: Option<u16>) -> Result<Option<WatchProbeCadence>, TestCaseError> {
        raw.map(|value| {
            let nz = NonZeroU16::new(value)
                .ok_or_else(|| TestCaseError::fail(format!("cadence {value} must be non-zero")))?;
            WatchProbeCadence::try_new(nz).map_err(|err| {
                TestCaseError::fail(format!("valid cadence {value} failed to construct: {err}"))
            })
        })
        .transpose()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn periodic_probes_require_scheduled_dst_pass_and_match_oracle(
            continuous in any::<bool>(),
            max_passes in max_passes_strategy(),
            static_verified in any::<bool>(),
            next_seed in prop_oneof![
                Just(0u64),
                Just(10u64),
                Just(EXPECTED_MAX_SEED_CURSOR),
                Just(EXPECTED_MAX_SEED_CURSOR + 1),
                Just(u64::MAX),
            ],
            (raw_cov_probe_every, raw_mutants_probe_every, completed_windows) in cadences_and_windows_strategy(),
            consecutive_harness_failures in 0u8..=(EXPECTED_MAX_CONSECUTIVE_HARNESS_FAILURES + 1),
        ) {
            let raw_max_passes = max_passes.as_u8();
            let cov_probe_every = build_cadence(raw_cov_probe_every)?;
            let mutants_probe_every = build_cadence(raw_mutants_probe_every)?;
            let Some(mut opts) = build_opts(None, None, max_passes, WatchCycleLimit::Once) else {
                prop_assert!(false, "default watch options must construct");
                return Ok(());
            };
            opts.exploration_mode = if continuous {
                WatchExplorationMode::Continuous
            } else {
                WatchExplorationMode::SinglePass
            };
            opts.cov_probe_every = cov_probe_every;
            opts.mutants_probe_every = mutants_probe_every;

            let state = CommitExplorationState {
                next_seed,
                completed_windows,
                consecutive_harness_failures,
                last_cov_reading: None,
                static_verified,
                last_event_id: None,
            };

            let actual = plan_cycle_passes(&opts, &state);
            let mut expected = Vec::new();
            if consecutive_harness_failures < EXPECTED_MAX_CONSECUTIVE_HARNESS_FAILURES {
                let is_initial = !continuous || !static_verified;
                let has_dst = raw_max_passes >= 2 && next_seed <= EXPECTED_MAX_SEED_CURSOR;
                let window_idx = completed_windows.saturating_add(1);
                if is_initial {
                    expected.push(WatchPassKind::StaticVerify);
                }
                if has_dst {
                    expected.push(WatchPassKind::DstSweep);
                }
                let run_cov = match cov_probe_every {
                    Some(c) => has_dst && window_idx.is_multiple_of(u32::from(c.as_u16())),
                    None => is_initial && raw_max_passes >= 3,
                };
                if run_cov {
                    expected.push(WatchPassKind::DstCovProbe);
                }
                let run_mutants = match mutants_probe_every {
                    Some(c) => has_dst && window_idx.is_multiple_of(u32::from(c.as_u16())),
                    None => is_initial && raw_max_passes == 4,
                };
                if run_mutants {
                    expected.push(WatchPassKind::DstMutantsProbe);
                }
            }

            prop_assert_eq!(&actual, &expected);
            if cov_probe_every.is_some() && actual.contains(&WatchPassKind::DstCovProbe) {
                prop_assert!(actual.contains(&WatchPassKind::DstSweep));
            }
            if mutants_probe_every.is_some() && actual.contains(&WatchPassKind::DstMutantsProbe) {
                prop_assert!(actual.contains(&WatchPassKind::DstSweep));
            }
            if raw_max_passes == 1 {
                prop_assert!(!actual.contains(&WatchPassKind::DstSweep));
                prop_assert!(!actual.contains(&WatchPassKind::DstCovProbe));
                prop_assert!(!actual.contains(&WatchPassKind::DstMutantsProbe));
            }
            if next_seed > EXPECTED_MAX_SEED_CURSOR {
                prop_assert!(!actual.contains(&WatchPassKind::DstSweep));
                if cov_probe_every.is_some() {
                    prop_assert!(!actual.contains(&WatchPassKind::DstCovProbe));
                }
                if mutants_probe_every.is_some() {
                    prop_assert!(!actual.contains(&WatchPassKind::DstMutantsProbe));
                }
            }
        }
    }
}
