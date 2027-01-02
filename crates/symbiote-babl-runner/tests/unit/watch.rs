use core::num::{NonZeroU8, NonZeroU16, NonZeroU32};
use core::str::FromStr;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_MAX_PASSES, DEFAULT_WATCH_PASS_BUDGET_SECS,
    DEFAULT_WATCH_POLL_MS, DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO, DstCovReading,
    DstCovReadingError, DstFailureOverflow, DstFailureScope, DstFailureWitness,
    DstFinishedWindowReceipt, GitRefName, LockedWatchScratchDir, MAX_CONSECUTIVE_HARNESS_FAILURES,
    MAX_PARSED_DST_FAILURES, MAX_SEED_CURSOR, MAX_SIGNAL_SUMMARY_BYTES, MAX_WATCH_CYCLES,
    MAX_WATCH_PASS_OUTPUT_BYTES, MAX_WATCH_PASSES, MAX_WATCH_PROBE_CADENCE,
    MAX_WATCH_WINDOW_BUDGET_MS, ParsedDstFailures, RoundRobinSelection, SafeGitRef,
    SafeGitRefError, SeedWindow, SeedWindowError, SignalLogPath, SignalLogRecord,
    WATCH_ARTIFACTS_DIR_NAME, WATCH_DST_FAILURE_TAG, WATCH_PRODUCER_ID,
    WATCH_SCRATCH_LOCK_FILE_NAME, WATCH_SCRATCH_ROOT_DIR_NAME, WATCH_SIGNAL_LOG_DIR_NAME,
    WATCH_SIGNAL_LOG_FILE_NAME, WATCH_TARGET_PREFIX, WATCH_WORKTREE_PREFIX, WatchBuildCacheAction,
    WatchCycleLimit, WatchDstSweepScope, WatchExplorationMode, WatchLogFormatVersion,
    WatchMaxCycles, WatchMaxPasses, WatchOptions, WatchPassBudgetSecs, WatchPassKind,
    WatchPassOutcome, WatchProbeCadence, WatchRepoPath, WatchScratchDir, WatchSignalLogDecodeError,
    WatchStopReason, WatchWindowBudgetMs, allows_harness_retry, append_signal_line_with_io,
    bounded_output_split_budgets, build_causal_parents, build_linked_tags,
    build_watch_command_spec, classify_nonzero_pass_outcome, collect_pass_artifacts_with_tag,
    default_scratch_dir_under, default_signal_log_path, default_watch_scratch_dir,
    emit_signal_record_from_parts, encode_observation_record_json, encode_repro_witness_json,
    execute_watch_dyn_with_cargo, execute_watch_with_ports,
    extract_mutant_crate_name_with_fallback, format_bounded_pass_output, format_pass_summary,
    has_dst_finished_window_receipt, load_signal_log, map_watch_scratch_lock_error,
    next_harness_failure_streak, next_watch_event_id, parse_and_replay_signal_log,
    parse_common_git_dir, parse_dst_cov_reading, parse_dst_failure_line, parse_dst_failure_records,
    parse_dst_failure_witnesses, parse_dst_failure_witnesses_with_tag, parse_dst_failures,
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

const OID_A: &str = "0123456789abcdef0123456789abcdef01234567";
const OID_B: &str = "fedcba9876543210fedcba9876543210fedcba98";

enum ScriptedStep {
    Output { exit: ProcessExit, stdout: String, stderr: String, create_wt_dir: bool },
    Cancelled,
    TimedOut(CliTimeoutSecs),
    IoErr(&'static str),
    UnconfirmedTimedOut(CliTimeoutSecs),
}

struct RecordedCall {
    spec: CommandSpec,
    env_policy: Option<ChildEnvPolicy>,
}

struct ScriptedWatchRunner {
    steps: VecDeque<ScriptedStep>,
    calls: Vec<RecordedCall>,
    clock: Arc<ManualClock>,
    tick_ms_per_pass: u64,
    interrupt_after_pass: Option<(usize, Arc<AtomicBool>)>,
    cargo_calls: usize,
}

impl ScriptedWatchRunner {
    fn new(clock: Arc<ManualClock>) -> Self {
        Self {
            steps: VecDeque::new(),
            calls: Vec::new(),
            clock,
            tick_ms_per_pass: 25,
            interrupt_after_pass: None,
            cargo_calls: 0,
        }
    }

    fn push_ok(&mut self, stdout: &str) {
        self.steps.push_back(ScriptedStep::Output {
            exit: ProcessExit::SUCCESS,
            stdout: stdout.to_owned(),
            stderr: String::new(),
            create_wt_dir: false,
        });
    }

    fn push_worktree_add_ok(&mut self) {
        self.steps.push_back(ScriptedStep::Output {
            exit: ProcessExit::SUCCESS,
            stdout: String::new(),
            stderr: String::new(),
            create_wt_dir: true,
        });
    }

    fn push_fail(&mut self, code: u8, stderr: &str) {
        self.steps.push_back(ScriptedStep::Output {
            exit: ProcessExit::Exited(ExitCode::new(code)),
            stdout: String::new(),
            stderr: stderr.to_owned(),
            create_wt_dir: false,
        });
    }

    fn push_step(&mut self, step: ScriptedStep) {
        self.steps.push_back(step);
    }

    fn next_step(&mut self, spec: &CommandSpec) -> ScriptedStep {
        let step = self.steps.pop_front().unwrap_or(ScriptedStep::Output {
            exit: ProcessExit::SUCCESS,
            stdout: String::new(),
            stderr: String::new(),
            create_wt_dir: false,
        });
        if let ScriptedStep::Output { create_wt_dir: true, .. } = &step
            && let Some(wt_arg) = spec.args.as_slice().get(5)
        {
            drop(fs::create_dir_all(wt_arg));
        }
        step
    }
}

impl ProcessRunner for ScriptedWatchRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.calls.push(RecordedCall { spec: spec.clone(), env_policy: None });
        match self.next_step(spec) {
            ScriptedStep::Output { exit, stdout, stderr, .. } => {
                Ok(ProcessOutput::new(exit, stdout, stderr))
            }
            ScriptedStep::TimedOut(timeout) | ScriptedStep::UnconfirmedTimedOut(timeout) => {
                Err(ProcessError::TimedOut { timeout })
            }
            ScriptedStep::IoErr(msg) => Err(ProcessError::IoFailed(msg.to_owned())),
            ScriptedStep::Cancelled => Err(ProcessError::IoFailed("cancelled".to_owned())),
        }
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.calls.push(RecordedCall { spec: spec.clone(), env_policy: Some(env_policy.clone()) });
        self.cargo_calls = self.cargo_calls.saturating_add(1);
        let _ = self.clock.advance_millis(self.tick_ms_per_pass);
        if let Some((trigger_at, ref flag)) = self.interrupt_after_pass
            && self.cargo_calls == trigger_at
        {
            flag.store(true, Ordering::Release);
        }
        if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire))
            && matches!(self.steps.front(), Some(ScriptedStep::Cancelled))
        {
            drop(self.steps.pop_front());
            return Ok(None);
        }
        match self.next_step(spec) {
            ScriptedStep::Output { exit, stdout, stderr, .. } => {
                Ok(Some(ProcessOutput::new(exit, stdout, stderr)))
            }
            ScriptedStep::Cancelled => Ok(None),
            ScriptedStep::TimedOut(timeout) => {
                Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout }))
            }
            ScriptedStep::UnconfirmedTimedOut(timeout) => {
                struct DummyProc;
                impl symbiote_adapter_cli::SpawnedProcess for DummyProc {
                    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                        Ok(None)
                    }
                    fn kill(&mut self) -> Result<(), ProcessError> {
                        Ok(())
                    }
                }
                Err(ProcessFailure::with_unconfirmed_stop(
                    ProcessError::TimedOut { timeout },
                    symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(DummyProc)),
                ))
            }
            ScriptedStep::IoErr(msg) => {
                Err(ProcessFailure::from_error(ProcessError::IoFailed(msg.to_owned())))
            }
        }
    }
}

struct SwapToDirRunner {
    inner: ScriptedWatchRunner,
    swap_path: PathBuf,
    swapped: bool,
}

impl ProcessRunner for SwapToDirRunner {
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

struct FailWriter(bool);

impl io::Write for FailWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.0 {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "write fail"))
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn fresh_temp_dir(label: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("symbiote-unit-watch-{label}-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

fn make_watch_options(
    scratch: Option<WatchScratchDir>,
    log: Option<SignalLogPath>,
) -> Option<WatchOptions> {
    Some(WatchOptions {
        git_ref: GitRefName::try_new(DEFAULT_WATCH_REF.to_owned()).ok()?,
        repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
        scratch_dir: scratch,
        signal_log_path: log,
        poll_ms: PollIntervalMs::const_new::<DEFAULT_WATCH_POLL_MS>(),
        pass_budget_secs: WatchPassBudgetSecs::const_new::<DEFAULT_WATCH_PASS_BUDGET_SECS>(),
        dst_seeds: SeedCount::const_new::<DEFAULT_WATCH_DST_SEEDS>(),
        max_passes: WatchMaxPasses::const_new::<DEFAULT_WATCH_MAX_PASSES>(),
        cycle_limit: WatchCycleLimit::Once,
        exploration_mode: WatchExplorationMode::SinglePass,
        cov_probe_every: None,
        mutants_probe_every: None,
        max_window_budget_ms: None,
        format: OutputFormat::Json,
    })
}

#[test]
fn domain_types_closed_sets_and_cycle_limit_laws_hold() {
    let checked = (|| -> Option<()> {
        assert_eq!(SafeGitRef::check("main"), Ok(()));
        assert_eq!(SafeGitRef::check("refs/heads/main"), Ok(()));
        assert_eq!(SafeGitRef::check("-bad"), Err(SafeGitRefError));
        assert_eq!(SafeGitRef::check("/bad"), Err(SafeGitRefError));
        assert_eq!(SafeGitRef::check("bad/"), Err(SafeGitRefError));
        assert_eq!(SafeGitRef::check("a..b"), Err(SafeGitRefError));
        assert_eq!(SafeGitRef::check("a//b"), Err(SafeGitRefError));

        assert!(GitRefName::try_new("main".to_owned()).is_ok());
        assert!(GitRefName::try_new("-flag".to_owned()).is_err());
        assert!(WatchRepoPath::try_new(".".to_owned()).is_ok());
        assert!(WatchRepoPath::try_new(String::new()).is_err());
        assert!(WatchScratchDir::try_new("/tmp/x".to_owned()).is_ok());
        let letters = || "/work/Müller/計画".to_owned();
        assert!(WatchRepoPath::try_new(letters()).is_ok());
        assert!(WatchScratchDir::try_new(letters()).is_ok());
        assert!(CommonGitDir::try_new(letters()).is_ok());
        let bidi = || "/work/\u{202e}".to_owned();
        assert!(WatchRepoPath::try_new(bidi()).is_err());
        assert!(WatchScratchDir::try_new(bidi()).is_err());
        assert!(CommonGitDir::try_new(bidi()).is_err());
        assert!(SignalLogPath::try_new("/tmp/x.jsonl".to_owned()).is_ok());

        assert_eq!(WatchLogFormatVersion::V1.as_u8(), 1);
        assert!(WatchLogFormatVersion::V1.is_legacy_v1());
        assert_eq!(WatchLogFormatVersion::CURRENT.as_u8(), 2);
        assert!(!WatchLogFormatVersion::CURRENT.is_legacy_v1());
        assert_eq!(WatchLogFormatVersion::try_from_u8(1), Some(WatchLogFormatVersion::V1));
        assert_eq!(WatchLogFormatVersion::try_from_u8(2), Some(WatchLogFormatVersion::CURRENT));
        assert_eq!(WatchLogFormatVersion::try_from_u8(0), None);
        assert_eq!(WatchLogFormatVersion::try_from_u8(3), None);
        assert_eq!(WatchLogFormatVersion::decode_wire(1), Ok(WatchLogFormatVersion::V1));
        assert_eq!(WatchLogFormatVersion::decode_wire(2), Ok(WatchLogFormatVersion::CURRENT));
        assert_eq!(
            WatchLogFormatVersion::decode_wire(0),
            Err(WatchSignalLogDecodeError::UnsupportedFormatVersion { found: 0 })
        );
        assert_eq!(
            WatchLogFormatVersion::decode_wire(3),
            Err(WatchSignalLogDecodeError::UnsupportedFormatVersion { found: 3 })
        );
        assert_eq!(WatchLogFormatVersion::from_str("1"), Ok(WatchLogFormatVersion::V1));
        assert_eq!(WatchLogFormatVersion::from_str("2"), Ok(WatchLogFormatVersion::CURRENT));
        assert!(WatchLogFormatVersion::from_str("0").is_err());
        assert!(WatchLogFormatVersion::from_str("3").is_err());
        assert!(WatchLogFormatVersion::from_str("abc").is_err());
        assert!(WatchLogFormatVersion::try_new(NonZeroU8::new(3)?).is_err());
        assert!(
            WatchSignalLogDecodeError::UnsupportedFormatVersion { found: 9 }
                .to_string()
                .contains("expected `1` or `2`")
        );
        assert!(
            WatchSignalLogDecodeError::InvalidSeedWindow { version: 2, detail: "bad".to_owned() }
                .to_string()
                .contains("format_version `2`")
        );

        let p1 = WatchMaxPasses::try_new(NonZeroU8::new(1)?).ok()?;
        let p2 = WatchMaxPasses::try_new(NonZeroU8::new(2)?).ok()?;
        let p3 = WatchMaxPasses::try_new(NonZeroU8::new(3)?).ok()?;
        let p4 = WatchMaxPasses::try_new(NonZeroU8::new(4)?).ok()?;
        assert_eq!(p1.as_u8(), 1);
        assert!(!p1.includes_dst());
        assert!(!p1.includes_cov_probe());
        assert!(!p1.includes_mutants_probe());
        assert!(p2.includes_dst());
        assert!(!p2.includes_cov_probe());
        assert!(p3.includes_cov_probe());
        assert!(!p3.includes_mutants_probe());
        assert_eq!(p4.as_u8(), MAX_WATCH_PASSES);
        assert!(p4.includes_mutants_probe());
        assert!(WatchMaxPasses::try_new(NonZeroU8::new(5)?).is_err());
        assert_eq!(WatchMaxPasses::from_str("1"), Ok(p1));
        assert!(WatchMaxPasses::from_str("0").is_err());
        assert!(WatchMaxPasses::from_str("abc").is_err());
        assert!(WatchMaxPasses::from_str("5").is_err());

        let c1 = WatchMaxCycles::try_new(NonZeroU32::new(1)?).ok()?;
        let cmax = WatchMaxCycles::try_new(NonZeroU32::new(MAX_WATCH_CYCLES)?).ok()?;
        assert_eq!(c1.as_u32(), 1);
        assert_eq!(cmax.as_u32(), MAX_WATCH_CYCLES);
        assert!(WatchMaxCycles::try_new(NonZeroU32::new(MAX_WATCH_CYCLES + 1)?).is_err());
        assert_eq!(WatchMaxCycles::from_str("1"), Ok(c1));
        assert!(WatchMaxCycles::from_str("0").is_err());
        assert!(WatchMaxCycles::from_str("abc").is_err());
        assert!(WatchMaxCycles::from_str("100001").is_err());

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn continuous_cadence_budget_mode_and_pass_kind_laws_hold() {
    let checked = (|| -> Option<()> {
        let cad2 = WatchProbeCadence::try_new(NonZeroU16::new(2)?).ok()?;
        assert_eq!(cad2.as_u16(), 2);
        assert!(!cad2.triggers_on_window(0));
        assert!(!cad2.triggers_on_window(1));
        assert!(cad2.triggers_on_window(2));
        assert!(WatchProbeCadence::try_new(NonZeroU16::new(MAX_WATCH_PROBE_CADENCE)?).is_ok());
        assert!(WatchProbeCadence::try_new(NonZeroU16::new(MAX_WATCH_PROBE_CADENCE + 1)?).is_err());
        assert_eq!(WatchProbeCadence::from_str("2"), Ok(cad2));
        assert!(WatchProbeCadence::from_str("0").is_err());
        assert!(WatchProbeCadence::from_str("abc").is_err());

        let wb = WatchWindowBudgetMs::try_new(NonZeroU32::new(500)?).ok()?;
        assert_eq!(wb.as_u32(), 500);
        assert_eq!(wb.as_u64(), 500);
        assert_eq!(wb.remaining_ms(200), 300);
        assert_eq!(wb.remaining_ms(500), 0);
        let pass_b = WatchPassBudgetSecs::const_new::<1>();
        assert_eq!(wb.effective_pass_budget_ms(200, pass_b), Some(300));
        assert_eq!(wb.effective_pass_budget_ms(500, pass_b), None);
        let wb_big = WatchWindowBudgetMs::try_new(NonZeroU32::new(5_000)?).ok()?;
        assert_eq!(wb_big.effective_pass_budget_ms(0, pass_b), Some(1_000));
        assert!(WatchWindowBudgetMs::try_new(NonZeroU32::new(MAX_WATCH_WINDOW_BUDGET_MS)?).is_ok());
        assert!(
            WatchWindowBudgetMs::try_new(NonZeroU32::new(MAX_WATCH_WINDOW_BUDGET_MS + 1)?).is_err()
        );
        assert_eq!(WatchWindowBudgetMs::from_str("500"), Ok(wb));
        assert!(WatchWindowBudgetMs::from_str("0").is_err());
        assert!(WatchWindowBudgetMs::from_str("abc").is_err());

        assert_eq!(WatchExplorationMode::default(), WatchExplorationMode::SinglePass);
        assert!(!WatchExplorationMode::SinglePass.is_continuous());
        assert!(WatchExplorationMode::Continuous.is_continuous());
        for &mode in WatchExplorationMode::members() {
            assert_eq!(WatchExplorationMode::from_str(mode.as_str()), Ok(mode));
        }

        assert_eq!(
            WatchPassKind::members(),
            &[
                WatchPassKind::StaticVerify,
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );
        for &kind in WatchPassKind::members() {
            assert_eq!(WatchPassKind::from_str(kind.as_str()), Ok(kind));
            assert!(kind.authorizes_observed());
        }
        assert_eq!(WatchPassKind::StaticVerify.signal_source(), SignalSource::StaticVerify);
        assert_eq!(WatchPassKind::DstSweep.signal_source(), SignalSource::DstSweep);
        assert_eq!(WatchPassKind::DstCovProbe.signal_source(), SignalSource::DstCov);
        assert_eq!(WatchPassKind::DstMutantsProbe.signal_source(), SignalSource::DstMutants);
        assert_eq!(WatchPassKind::StaticVerify.work_stratum(), WorkStratum::L3);
        assert_eq!(WatchPassKind::DstSweep.work_stratum(), WorkStratum::L2);
        assert_eq!(WatchPassKind::DstCovProbe.work_stratum(), WorkStratum::L2);
        assert_eq!(WatchPassKind::DstMutantsProbe.work_stratum(), WorkStratum::L2);
        assert_eq!(
            WatchPassKind::StaticVerify.prevention_layer(),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(WatchPassKind::DstSweep.prevention_layer(), PreventionLayer::Evaluation);
        assert_eq!(WatchPassKind::DstCovProbe.prevention_layer(), PreventionLayer::Evaluation);
        assert_eq!(WatchPassKind::DstMutantsProbe.prevention_layer(), PreventionLayer::Evaluation);

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn pass_outcome_harness_retry_and_cycle_limit_laws_hold() {
    assert!(WatchPassOutcome::Passed.is_passed());
    assert!(!WatchPassOutcome::OracleFailed.is_passed());
    assert!(!WatchPassOutcome::HarnessFailed.is_passed());
    assert!(WatchPassOutcome::OracleFailed.is_failure());
    assert!(WatchPassOutcome::HarnessFailed.is_failure());
    assert!(!WatchPassOutcome::Passed.is_failure());
    assert!(!WatchPassOutcome::TimedOut.is_failure());
    assert!(!WatchPassOutcome::Preempted.is_failure());
    assert!(WatchPassOutcome::Passed.emits_signal());
    assert!(!WatchPassOutcome::Preempted.emits_signal());
    assert!(WatchPassOutcome::Passed.advances_seed_cursor());
    assert!(WatchPassOutcome::OracleFailed.advances_seed_cursor());
    assert!(!WatchPassOutcome::HarnessFailed.advances_seed_cursor());
    assert!(!WatchPassOutcome::TimedOut.advances_seed_cursor());
    assert!(!WatchPassOutcome::Preempted.advances_seed_cursor());
    for &outcome in WatchPassOutcome::members() {
        assert_eq!(WatchPassOutcome::from_str(outcome.as_str()), Ok(outcome));
    }

    assert!(allows_harness_retry(0));
    assert!(allows_harness_retry(MAX_CONSECUTIVE_HARNESS_FAILURES - 1));
    assert!(!allows_harness_retry(MAX_CONSECUTIVE_HARNESS_FAILURES));
    assert_eq!(next_harness_failure_streak(2, WatchPassOutcome::Passed), 0);
    assert_eq!(next_harness_failure_streak(2, WatchPassOutcome::OracleFailed), 0);
    assert_eq!(next_harness_failure_streak(0, WatchPassOutcome::HarnessFailed), 1);
    assert_eq!(
        next_harness_failure_streak(
            MAX_CONSECUTIVE_HARNESS_FAILURES,
            WatchPassOutcome::HarnessFailed
        ),
        MAX_CONSECUTIVE_HARNESS_FAILURES
    );
    assert_eq!(next_harness_failure_streak(2, WatchPassOutcome::TimedOut), 2);
    assert_eq!(next_harness_failure_streak(2, WatchPassOutcome::Preempted), 2);

    assert_eq!(WatchCycleLimit::default(), WatchCycleLimit::UntilInterrupted);
    assert_eq!(
        WatchCycleLimit::Once.stop_reason_after_cycle(0, true),
        Some(WatchStopReason::Interrupted)
    );
    assert_eq!(WatchCycleLimit::Once.stop_reason_after_cycle(0, false), None);
    assert_eq!(
        WatchCycleLimit::Once.stop_reason_after_cycle(1, false),
        Some(WatchStopReason::CompletedOnce)
    );
    let lim2 = WatchMaxCycles::const_new::<2>();
    assert_eq!(WatchCycleLimit::Bounded(lim2).stop_reason_after_cycle(1, false), None);
    assert_eq!(
        WatchCycleLimit::Bounded(lim2).stop_reason_after_cycle(2, false),
        Some(WatchStopReason::MaxCyclesReached)
    );
    assert_eq!(WatchCycleLimit::UntilInterrupted.stop_reason_after_cycle(99, false), None);
}

#[test]
fn validation_helpers_and_signal_emission_enforce_bounds() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("helpers");
        assert!(parse_watch_working_dir("/tmp/ok".to_owned()).is_ok());
        assert!(parse_watch_working_dir(String::new()).is_err());

        assert!(build_watch_command_spec("git", vec!["status".to_owned()], None).is_ok());
        assert!(
            build_watch_command_spec("cargo", vec!["xtask".to_owned()], Some("/tmp/wt")).is_ok()
        );
        assert!(build_watch_command_spec("", vec![], None).is_err());
        assert!(build_watch_command_spec("git", vec!["a".to_owned(); 200], None).is_err());
        assert!(build_watch_command_spec("git", vec![], Some("")).is_err());

        let clock = Arc::new(ManualClock::new());
        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        let repo = WatchRepoPath::try_new(".".to_owned()).ok()?;
        assert!(
            run_git_command_with_program(
                &mut runner,
                "",
                &repo,
                vec![],
                CliTimeoutSecs::const_new::<5>()
            )
            .is_err()
        );

        assert!(parse_signal_summary("valid summary".to_owned()).is_ok());
        assert!(parse_signal_summary(String::new()).is_err());
        assert!(parse_watch_scratch_dir("/tmp/scratch".to_owned()).is_ok());
        assert!(parse_watch_scratch_dir(String::new()).is_err());
        assert!(parse_common_git_dir("/tmp/repo/.git".to_owned()).is_ok());
        assert!(parse_common_git_dir(String::new()).is_err());
        assert!(parse_common_git_dir("line1\nline2".to_owned()).is_err());
        assert!(parse_signal_log_path("/tmp/signals.jsonl".to_owned()).is_ok());
        assert!(parse_signal_log_path(String::new()).is_err());

        // CommonGitDir and durable default signal-log resolution (relative, absolute, explicit, fail-closed)
        let t30 = CliTimeoutSecs::const_new::<DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS>();
        let rel_repo = WatchRepoPath::try_new("/work/repo".to_owned()).ok()?;
        let mut r_git = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_git.push_ok(".git\n");
        let common_rel = resolve_common_git_dir(&mut r_git, &rel_repo, t30).ok()?;
        assert_eq!(common_rel.as_str(), "/work/repo/.git");
        let default_log = default_signal_log_path(&common_rel).ok()?;
        assert_eq!(
            default_log.as_str(),
            format!("/work/repo/.git/{WATCH_SIGNAL_LOG_DIR_NAME}/{WATCH_SIGNAL_LOG_FILE_NAME}")
        );

        r_git.push_ok("/shared/main/.git\n");
        let wt_log = resolve_default_signal_log_path(&mut r_git, &rel_repo, t30).ok()?;
        assert_eq!(
            wt_log.as_str(),
            format!("/shared/main/.git/{WATCH_SIGNAL_LOG_DIR_NAME}/{WATCH_SIGNAL_LOG_FILE_NAME}")
        );

        let explicit = SignalLogPath::try_new("/custom/signals.jsonl".to_owned()).ok()?;
        assert_eq!(
            resolve_signal_log_path(Some(&explicit), &mut r_git, &rel_repo, t30).ok(),
            Some(explicit)
        );
        r_git.push_ok("../../.git\n");
        let resolved_none = resolve_signal_log_path(None, &mut r_git, &rel_repo, t30).ok()?;
        assert_eq!(
            resolved_none.as_str(),
            format!(
                "/work/repo/../../.git/{WATCH_SIGNAL_LOG_DIR_NAME}/{WATCH_SIGNAL_LOG_FILE_NAME}"
            )
        );

        // Fail-closed on empty output, git exit error, oversized resolved common dir, and oversized log path
        r_git.push_ok("   \n");
        assert!(resolve_common_git_dir(&mut r_git, &rel_repo, t30).is_err());
        r_git.push_fail(128, "not a git repository");
        assert!(resolve_default_signal_log_path(&mut r_git, &rel_repo, t30).is_err());
        let long_repo = WatchRepoPath::try_new("r".repeat(4095)).ok()?;
        r_git.push_ok(".git\n");
        assert!(resolve_common_git_dir(&mut r_git, &long_repo, t30).is_err());
        let long_common = CommonGitDir::try_new("g".repeat(4090)).ok()?;
        assert!(default_signal_log_path(&long_common).is_err());

        let e1 = EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?;
        assert!(build_causal_parents(vec![e1]).is_ok());
        assert!(build_causal_parents(vec![e1, e1]).is_err());
        assert_eq!(next_watch_event_id(0).ok().map(|id| *id.seq()), Some(1));
        assert!(next_watch_event_id(i64::MAX as u64).is_err());

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn emit_signal_record_from_parts_rejects_every_invalid_field() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("emit-parts");
        let log_file = dir.join("emit.jsonl");
        let e1 = EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?;
        let oid = GitOid::try_new(OID_A).ok()?;
        let sim_tag = RequirementTag::parse(WATCH_DST_FAILURE_TAG).ok()?;
        let k = WatchPassKind::StaticVerify;
        let emit_err = |path: &Path,
                        seq: &mut u64,
                        status: ClaimStatus,
                        summary: &str,
                        parents: Vec<EventId>,
                        tags: Vec<RequirementTag>| {
            emit_signal_record_from_parts(
                path,
                seq,
                &oid,
                k,
                status,
                summary.to_owned(),
                parents,
                tags,
                None,
                None,
                None,
            )
            .is_err()
        };
        let mut seq_max = i64::MAX as u64;
        assert!(emit_err(&log_file, &mut seq_max, ClaimStatus::Observed, "ok", vec![], vec![]));
        let mut seq0 = 0u64;
        assert!(emit_err(&log_file, &mut seq0, ClaimStatus::Observed, "", vec![], vec![]));
        assert!(emit_err(&log_file, &mut seq0, ClaimStatus::Observed, "ok", vec![e1, e1], vec![]));
        assert!(emit_err(
            &log_file,
            &mut seq0,
            ClaimStatus::Observed,
            "ok",
            vec![],
            vec![sim_tag.clone(), sim_tag.clone()],
        ));
        assert!(build_linked_tags(vec![sim_tag.clone()]).is_ok());
        assert!(build_linked_tags(vec![sim_tag.clone(), sim_tag]).is_err());
        assert!(emit_err(&log_file, &mut seq0, ClaimStatus::Accepted, "ok", vec![], vec![]));
        assert!(emit_err(Path::new(""), &mut seq0, ClaimStatus::Observed, "ok", vec![], vec![]));
        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn signal_record_encoding_writer_sync_and_replay_enforce_contracts() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("encode-sync");
        let e1 = EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?;
        let summary = SignalSummary::try_new("ok".to_owned()).ok()?;
        let event = parse_signal_event_params(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L3,
            status: ClaimStatus::Observed,
            commit_oid: GitOid::try_new(OID_A).ok()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: summary.clone(),
                target_layer: Some(PreventionLayer::DeterministicTool),
                witness: None,
            }),
        })
        .ok()?;
        let encoded = encode_observation_record_json(
            e1,
            &event,
            &summary,
            PreventionLayer::DeterministicTool,
            None,
            None,
            None,
        );
        let decoded: SignalLogRecord = serde_json::from_str(&encoded).ok()?;
        assert_eq!(decoded.event_id, e1);
        assert_eq!(decoded.event, event);
        assert!(serde_json::to_string(&decoded).is_ok());

        let w = SeedWindow::try_new(0, SeedCount::const_new::<10>())?;
        let r = DstCovReading::try_new(80, 100)?;
        let witness = ReproWitness::SurvivingMutant {
            mutant: MutantSpec::try_new("crates/symbiote-kernel/src/lib.rs:1:1: x".to_owned())
                .ok()?,
            target_crate: CrateName::try_new("symbiote-kernel".to_owned()).ok()?,
            artifact_digest: None,
        };
        let rich_event = parse_signal_event_params(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::DstMutants,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: GitOid::try_new(OID_A).ok()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: summary.clone(),
                target_layer: Some(PreventionLayer::Evaluation),
                witness: Some(witness.clone()),
            }),
        })
        .ok()?;
        let rich_encoded = encode_observation_record_json(
            e1,
            &rich_event,
            &summary,
            PreventionLayer::Evaluation,
            Some(&witness),
            Some(w),
            Some(r),
        );
        let rich_decoded: SignalLogRecord = serde_json::from_str(&rich_encoded).ok()?;
        assert_eq!(rich_decoded.seed_window, Some(w));
        assert_eq!(rich_decoded.coverage_reading, Some(r));
        assert!(serde_json::to_string(&rich_decoded).is_ok());

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn signal_writer_sync_and_replay_enforce_fail_closed_contracts() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("writer-sync-replay");
        let mut ok_writer = FailWriter(false);
        assert!(write_signal_line(&mut ok_writer, "{}").is_ok());
        let mut bad_writer = FailWriter(true);
        assert!(write_signal_line(&mut bad_writer, "{}").is_err());

        // Empty path exercises empty-parent filter + open error; failing write/sync exercise write/sync errors.
        assert!(
            append_signal_line_with_io(Path::new(""), "{}", write_signal_line_file, |_| Ok(()))
                .is_err()
        );
        let sync_target = dir.join("sync.jsonl");
        assert!(
            append_signal_line_with_io(
                &sync_target,
                "{}",
                |_, _| Err(RunnerError::Io { operation: "write", detail: "fail".to_owned() }),
                |_| Ok(()),
            )
            .is_err()
        );
        assert!(
            append_signal_line_with_io(&sync_target, "{}", write_signal_line_file, |_| {
                Err(io::Error::other("sync"))
            })
            .is_err()
        );
        assert!(
            append_signal_line_with_io(&sync_target, "{}", write_signal_line_file, |_| Ok(()))
                .is_ok()
        );
        if let Ok(lf) =
            fs::OpenOptions::new().create(true).read(true).append(true).open(&sync_target)
            && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "hold watch lock")
        {
            assert!(
                append_signal_line_with_io(&sync_target, "{}", write_signal_line_file, |_| Ok(()))
                    .is_err()
            );
            drop(held);
        }

        let valid_v2_jsonl =
            include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl");
        let (records, log) = parse_and_replay_signal_log(&format!("\n{valid_v2_jsonl}\n")).ok()?;
        assert_eq!(records.len(), 2);
        assert_eq!(log.len(), 2);
        assert!(records.iter().all(|rec| rec.format_version == WatchLogFormatVersion::CURRENT));

        let valid_v1_jsonl =
            include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");
        let (v1_records, v1_log) = parse_and_replay_signal_log(valid_v1_jsonl).ok()?;
        assert_eq!(v1_records.len(), 2);
        assert_eq!(v1_log.len(), 2);
        assert!(v1_records.iter().all(|rec| rec.format_version == WatchLogFormatVersion::V1));

        let bad_version =
            valid_v2_jsonl.replacen("\"format_version\":2", "\"format_version\":3", 1);
        assert!(parse_and_replay_signal_log(&bad_version).is_err());
        let zero_version =
            valid_v2_jsonl.replacen("\"format_version\":2", "\"format_version\":0", 1);
        assert!(parse_and_replay_signal_log(&zero_version).is_err());
        let first_line = valid_v2_jsonl.lines().next()?;
        assert!(parse_and_replay_signal_log(&format!("{first_line}\n{first_line}\n")).is_err());
        assert!(load_signal_log(&dir).is_err());

        // Strict version-keyed seed_window validation (V1 rejects V2 shape & OOB/bad next_seed;
        // V2 rejects legacy V1 derived fields).
        let cont_v1 = include_str!(
            "../../../../apps/symbiote/tests/fixtures/watch_continuous_signal_log_v1.jsonl"
        );
        let cont_v2 = include_str!(
            "../../../../apps/symbiote/tests/fixtures/watch_continuous_signal_log_v2.jsonl"
        );
        let v1_bad_bounds = cont_v1.replacen("\"next_seed\":10", "\"next_seed\":11", 1);
        assert!(parse_and_replay_signal_log(&v1_bad_bounds).is_err());
        let v1_v2_shape = cont_v2.replacen(
            "\"format_version\":2,\"seed_window\"",
            "\"format_version\":1,\"seed_window\"",
            1,
        );
        assert!(parse_and_replay_signal_log(&v1_v2_shape).is_err());
        let v2_v1_shape = cont_v1.replacen(
            "\"format_version\":1,\"seed_window\"",
            "\"format_version\":2,\"seed_window\"",
            1,
        );
        assert!(parse_and_replay_signal_log(&v2_v1_shape).is_err());

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_runs_startup_cleanup_isolated_target_dir_and_emits_signals() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("happy");
        let scratch = dir.join("scratch");
        let stale_wt = scratch.join(format!("{WATCH_WORKTREE_PREFIX}old-1"));
        let stale_target = scratch.join(format!("{WATCH_TARGET_PREFIX}old-1"));
        let unrelated = scratch.join("keep-me.txt");
        fs::create_dir_all(&stale_wt).ok()?;
        fs::create_dir_all(&stale_target).ok()?;
        fs::write(&unrelated, "keep").ok()?;

        // Pre-seed one signal from a foreign producer (producer=1) in the durable common Git dir.
        let common_git = dir.join("common-git");
        let durable_dir = common_git.join(WATCH_SIGNAL_LOG_DIR_NAME);
        fs::create_dir_all(&durable_dir).ok()?;
        let foreign_line =
            include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl")
                .lines()
                .next()?
                .replacen("\"producer\":7", "\"producer\":1", 1);
        fs::write(durable_dir.join(WATCH_SIGNAL_LOG_FILE_NAME), format!("{foreign_line}\n"))
            .ok()?;

        let mut opts = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            None,
        )?;
        opts.cycle_limit = WatchCycleLimit::Once;

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(42)?);
        let interrupt = AtomicBool::new(false);

        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner.push_ok(&format!("{}\n", common_git.to_string_lossy()));
        runner.push_ok("");
        runner.push_ok("");
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_worktree_add_ok();
        runner.push_ok("verify ok");
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_ok("dst ok");
        runner.push_ok("");
        runner.push_ok("");

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;

        assert_eq!(report.stop_reason, WatchStopReason::CompletedOnce);
        assert_eq!(report.signals_emitted, 2);
        assert_eq!(report.cleaned_worktrees, 2);
        assert_eq!(report.last_completed_commit.as_ref().map(GitOid::as_str), Some(OID_A));
        assert!(!stale_wt.exists());
        assert!(!stale_target.exists());
        assert!(unrelated.exists());
        assert!(Path::new(report.signal_log_path.as_str()).starts_with(&common_git));

        let cargo_calls: Vec<&RecordedCall> =
            runner.calls.iter().filter(|c| c.spec.program.as_str() == "cargo").collect();
        assert_eq!(cargo_calls.len(), 2);
        for call in cargo_calls {
            let SharedBuildCacheMode::SharedTargetDir(ref target) =
                *call.env_policy.as_ref()?.build_cache()
            else {
                return None;
            };
            assert!(target.as_str().contains(WATCH_TARGET_PREFIX));
        }

        let (records, log) = load_signal_log(Path::new(report.signal_log_path.as_str())).ok()?;
        assert_eq!(records.len(), 3);
        assert_eq!(log.len(), 3);

        // Resume on existing log continues monotonic LocalSeq for producer 7 (seq=3) and max_passes=1.
        let mut opts2 = opts;
        opts2.max_passes = WatchMaxPasses::const_new::<1>();
        let mut runner2 = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner2.push_ok(&format!("{}\n", common_git.to_string_lossy()));
        runner2.push_ok(&format!("{OID_B}\n"));
        runner2.push_worktree_add_ok();
        runner2.push_ok("verify ok");
        runner2.push_ok("");
        runner2.push_ok("");
        let report2 =
            execute_watch_with_ports(&opts2, &mut runner2, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(report2.passes[0].event_id.map(|id| *id.seq()), Some(3));

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_handles_preemption_failures_and_timeouts() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("preempt-and-outcomes");
        let log_file = dir.join("nested").join("signals.jsonl");

        let mut opts = make_watch_options(
            None,
            Some(SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?),
        )?;
        opts.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<3>());

        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(9)?);
        let interrupt = AtomicBool::new(false);

        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        // Startup common Git directory discovery for default per-repo scratch_dir.
        runner.push_ok(".git\n");
        // Cycle 1: OID_A -> pass 1 fails with control-only stderr ("\x07") -> rev-parse returns OID_B -> PREEMPT!
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_worktree_add_ok();
        runner.push_fail(1, "\x07");
        runner.push_ok(&format!("{OID_B}\n"));
        runner.push_ok("");
        runner.push_ok("");
        // Cycle 2: pending OID_B -> pass 1 fails with empty stderr -> pass 2 timed out
        runner.push_worktree_add_ok();
        runner.push_fail(2, "   ");
        runner.push_ok(&format!("{OID_B}\n"));
        runner.push_step(ScriptedStep::TimedOut(CliTimeoutSecs::const_new::<30>()));
        runner.push_ok("");
        runner.push_ok("");
        // Cycle 3: idle OID_B -> stop
        runner.push_ok(&format!("{OID_B}\n"));

        let report =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(report.stop_reason, WatchStopReason::MaxCyclesReached);
        assert_eq!(report.preemptions, 1);
        assert_eq!(report.signals_emitted, 3);
        assert_eq!(report.passes[0].outcome, WatchPassOutcome::HarnessFailed);
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::Preempted);
        assert_eq!(report.passes[2].outcome, WatchPassOutcome::HarnessFailed);
        assert_eq!(report.passes[3].outcome, WatchPassOutcome::TimedOut);

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_handles_idle_waits_unconfirmed_timeouts_and_interrupts() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("idle-and-interrupts");
        let scratch = dir.join("scratch");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(9)?);
        let interrupt = AtomicBool::new(false);

        let mut opts = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(dir.join("s2.jsonl").to_string_lossy().into_owned()).ok()?),
        )?;
        opts.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<3>());

        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_worktree_add_ok();
        runner.push_step(ScriptedStep::UnconfirmedTimedOut(CliTimeoutSecs::const_new::<10>()));
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_step(ScriptedStep::IoErr("spawn failed"));
        runner.push_ok("");
        runner.push_ok("");
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_ok(&format!("{OID_A}\n"));
        let rep =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(rep.cycles_executed, 3);
        assert_eq!(rep.passes[0].outcome, WatchPassOutcome::TimedOut);
        assert_eq!(rep.passes[1].outcome, WatchPassOutcome::HarnessFailed);

        let pre_interrupt = AtomicBool::new(true);
        let mut runner_pre = ScriptedWatchRunner::new(Arc::clone(&clock));
        let rep_pre = execute_watch_with_ports(
            &opts,
            &mut runner_pre,
            &clock,
            &temp_id,
            &drain,
            &pre_interrupt,
        )
        .ok()?;
        assert_eq!(rep_pre.stop_reason, WatchStopReason::Interrupted);

        let mid_flag = Arc::new(AtomicBool::new(false));
        let mut runner_cancel = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner_cancel.interrupt_after_pass = Some((1, Arc::clone(&mid_flag)));
        runner_cancel.push_ok(&format!("{OID_A}\n"));
        runner_cancel.push_worktree_add_ok();
        runner_cancel.push_step(ScriptedStep::Cancelled);
        runner_cancel.push_ok("");
        runner_cancel.push_ok("");
        let rep_cancel = execute_watch_with_ports(
            &opts,
            &mut runner_cancel,
            &clock,
            &temp_id,
            &drain,
            &mid_flag,
        )
        .ok()?;
        assert_eq!(rep_cancel.stop_reason, WatchStopReason::Interrupted);
        assert_eq!(rep_cancel.passes[0].outcome, WatchPassOutcome::Preempted);

        let after_p1 = Arc::new(AtomicBool::new(false));
        let mut runner_after_p1 = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner_after_p1.interrupt_after_pass = Some((1, Arc::clone(&after_p1)));
        runner_after_p1.push_ok(&format!("{OID_A}\n"));
        runner_after_p1.push_worktree_add_ok();
        runner_after_p1.push_ok("pass 1 ok");
        runner_after_p1.push_ok("");
        runner_after_p1.push_ok("");
        let rep_after_p1 = execute_watch_with_ports(
            &opts,
            &mut runner_after_p1,
            &clock,
            &temp_id,
            &drain,
            &after_p1,
        )
        .ok()?;
        assert_eq!(rep_after_p1.stop_reason, WatchStopReason::Interrupted);
        assert_eq!(rep_after_p1.passes.len(), 1);

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_propagates_git_and_path_errors_cleanly() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("errors");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(5)?);
        let interrupt = AtomicBool::new(false);
        let file_blocker = dir.join("not-a-dir");
        fs::write(&file_blocker, "x").ok()?;

        // Invalid cargo_bin, invalid default scratch_dir (contains newline), oversized default signal log
        let base_opts = make_watch_options(None, None)?;
        let mut r0 = ScriptedWatchRunner::new(Arc::clone(&clock));
        assert!(
            execute_watch_dyn_with_cargo(
                &base_opts, &mut r0, &clock, &temp_id, &drain, &interrupt, ""
            )
            .is_err()
        );
        let bad_temp = ManualTempIdPort::new(PathBuf::from("bad\ndir"), NonZeroU32::MIN);
        r0.push_ok(".git\n");
        assert!(
            execute_watch_with_ports(&base_opts, &mut r0, &clock, &bad_temp, &drain, &interrupt)
                .is_err()
        );
        let mut r_bad_common = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_bad_common.push_ok("   \n");
        assert!(
            execute_watch_with_ports(
                &base_opts,
                &mut r_bad_common,
                &clock,
                &temp_id,
                &drain,
                &interrupt
            )
            .is_err()
        );

        // scratch_dir exists as regular file -> read_dir error; child under regular file -> create_dir_all error
        let ok_log =
            Some(SignalLogPath::try_new(dir.join("ok.jsonl").to_string_lossy().into_owned()).ok()?);
        let opts_file_scratch = make_watch_options(
            Some(WatchScratchDir::try_new(file_blocker.to_string_lossy().into_owned()).ok()?),
            ok_log.clone(),
        )?;
        assert!(matches!(
            execute_watch_with_ports(
                &opts_file_scratch,
                &mut r0,
                &clock,
                &temp_id,
                &drain,
                &interrupt
            ),
            Err(RunnerError::Io { .. })
        ));
        let opts_sub_file = make_watch_options(
            Some(
                WatchScratchDir::try_new(file_blocker.join("sub").to_string_lossy().into_owned())
                    .ok()?,
            ),
            ok_log,
        )?;
        assert!(matches!(
            execute_watch_with_ports(&opts_sub_file, &mut r0, &clock, &temp_id, &drain, &interrupt),
            Err(RunnerError::Io { .. })
        ));

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_propagates_git_command_errors_cleanly() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("git-errors");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(5)?);
        let interrupt = AtomicBool::new(false);
        let scratch = dir.join("scratch");
        let common_git = dir.join("common-git");
        let common_out = format!("{}\n", common_git.to_string_lossy());
        let opts = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            None,
        )?;
        let mut r_io = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_io.push_ok(&common_out);
        r_io.push_step(ScriptedStep::IoErr("git missing"));
        assert!(
            execute_watch_with_ports(&opts, &mut r_io, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_exit = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_exit.push_ok(&common_out);
        r_exit.push_fail(128, "unknown revision");
        assert!(
            execute_watch_with_ports(&opts, &mut r_exit, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_bad_oid = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_bad_oid.push_ok(&common_out);
        r_bad_oid.push_ok("not-a-hex-oid");
        assert!(
            execute_watch_with_ports(&opts, &mut r_bad_oid, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_wt_fail = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_wt_fail.push_ok(&common_out);
        r_wt_fail.push_ok(&format!("{OID_A}\n"));
        r_wt_fail.push_fail(128, "worktree add failed");
        r_wt_fail.push_ok("");
        r_wt_fail.push_ok("");
        assert!(
            execute_watch_with_ports(&opts, &mut r_wt_fail, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_mid_fail = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_mid_fail.push_ok(&common_out);
        r_mid_fail.push_ok(&format!("{OID_A}\n"));
        r_mid_fail.push_worktree_add_ok();
        r_mid_fail.push_ok("verify ok");
        r_mid_fail.push_fail(128, "ref deleted");
        r_mid_fail.push_ok("");
        r_mid_fail.push_ok("");
        assert!(
            execute_watch_with_ports(&opts, &mut r_mid_fail, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_propagates_pin_target_and_log_io_errors() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("pin-and-log-errors");
        let scratch = dir.join("scratch");
        fs::create_dir_all(&scratch).ok()?;
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let interrupt = AtomicBool::new(false);

        // 1) Pre-create a regular file at exact target_path -> pin_detached_worktree create_dir_all fails
        let pinned_temp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(77)?);
        let expected_target = scratch.join(format!("{WATCH_TARGET_PREFIX}{}-77-1", &OID_A[..12]));
        fs::write(&expected_target, "blocker").ok()?;
        let mut r_pin = ScriptedWatchRunner::new(Arc::clone(&clock));
        let repo = WatchRepoPath::try_new(".".to_owned()).ok()?;
        let oid = GitOid::try_new(OID_A).ok()?;
        let t10 = CliTimeoutSecs::const_new::<10>();
        assert!(
            symbiote_babl_runner::watch::pin_detached_worktree(
                &mut r_pin,
                &repo,
                &scratch,
                &oid,
                &pinned_temp,
                t10
            )
            .is_err()
        );
        let wt_too_long = PathBuf::from("a".repeat(4070));
        assert!(
            symbiote_babl_runner::watch::pin_detached_worktree(
                &mut r_pin,
                &repo,
                &wt_too_long,
                &oid,
                &pinned_temp,
                t10
            )
            .is_err()
        );
        let target_too_long = PathBuf::from("a".repeat(4060));
        assert!(
            symbiote_babl_runner::watch::pin_detached_worktree(
                &mut r_pin,
                &repo,
                &target_too_long,
                &oid,
                &pinned_temp,
                t10
            )
            .is_err()
        );

        // 2) Signal log swapped to a directory mid-run -> emit_pass_signal fails mid-pass
        let swap_log = dir.join("mid-pass-swap.jsonl");
        fs::write(&swap_log, "").ok()?;
        let opts_bad_log = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(swap_log.to_string_lossy().into_owned()).ok()?),
        )?;
        let mut r_log_inner = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_log_inner.push_ok(&format!("{OID_A}\n"));
        r_log_inner.push_worktree_add_ok();
        r_log_inner.push_ok("verify ok");
        r_log_inner.push_ok("");
        r_log_inner.push_ok("");
        let mut r_log = SwapToDirRunner { inner: r_log_inner, swap_path: swap_log, swapped: false };
        assert!(
            execute_watch_with_ports(
                &opts_bad_log,
                &mut r_log,
                &clock,
                &pinned_temp,
                &drain,
                &interrupt
            )
            .is_err()
        );

        // 3) Signal log path is an existing directory -> load_signal_log fails
        let dir_log = dir.join("dir-as-log");
        fs::create_dir_all(&dir_log).ok()?;
        let opts_dir_log = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(dir_log.to_string_lossy().into_owned()).ok()?),
        )?;
        assert!(
            execute_watch_with_ports(
                &opts_dir_log,
                &mut r_log,
                &clock,
                &pinned_temp,
                &drain,
                &interrupt
            )
            .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn seed_window_cov_reading_mutant_parsers_and_rehydration_enforce_invariants() {
    let checked = (|| -> Option<()> {
        let count10 = SeedCount::const_new::<10>();
        let w0 = SeedWindow::try_new(0, count10)?;
        assert_eq!(w0.start_seed(), 0);
        assert_eq!(w0.seed_count(), count10);
        assert_eq!(w0.next_seed(), 10);
        assert!(SeedWindow::try_new(MAX_SEED_CURSOR + 1, count10).is_none());

        let w_json = serde_json::to_string(&w0).ok()?;
        assert!(!w_json.contains("workflow_seed"));
        assert!(!w_json.contains("schedule_seed"));
        assert!(!w_json.contains("fault_seed"));
        assert_eq!(serde_json::from_str::<SeedWindow>(&w_json).ok(), Some(w0));
        assert!(serde_json::from_str::<SeedWindow>("{}").is_err());
        let bad_oob = w_json.replacen("\"start_seed\":0", "\"start_seed\":1000000001", 1);
        assert!(serde_json::from_str::<SeedWindow>(&bad_oob).is_err());
        let bad_next = w_json.replacen("\"next_seed\":10", "\"next_seed\":11", 1);
        assert!(serde_json::from_str::<SeedWindow>(&bad_next).is_err());
        assert!(
            SeedWindowError::StartOutOfBounds { start_seed: MAX_SEED_CURSOR + 1 }
                .to_string()
                .contains("exceeds maximum")
        );
        assert!(SeedWindowError::InconsistentNextSeed.to_string().contains("does not match"));

        let r0 = DstCovReading::try_new(150, 200)?;
        let r1 = DstCovReading::try_new(160, 200)?;
        let r_full = DstCovReading::try_new(200, 200)?;
        assert_eq!(r0.covered_lines(), 150);
        assert_eq!(r0.total_lines(), 200);
        assert_eq!(r0.uncovered_lines(), 50);
        assert!(r0.is_plateau_after(r0));
        assert!(!r1.is_plateau_after(r0));
        assert!(!r_full.is_plateau_after(r_full));
        assert!(DstCovReading::try_new(201, 200).is_none());
        let r_json = serde_json::to_string(&r0).ok()?;
        assert_eq!(serde_json::from_str::<DstCovReading>(&r_json).ok(), Some(r0));
        assert!(serde_json::from_str::<DstCovReading>("{}").is_err());
        assert!(
            serde_json::from_str::<DstCovReading>(r#"{"covered_lines":201,"total_lines":200}"#)
                .is_err()
        );
        assert!(
            DstCovReadingError { covered_lines: 201, total_lines: 200 }
                .to_string()
                .contains("exceeds")
        );

        assert_eq!(
            parse_dst_cov_reading("header\nTOTAL  75%  80%  75%  (lines: 150/200)\n"),
            Some(r0)
        );
        assert_eq!(parse_dst_cov_reading("no total line"), None);
        assert_eq!(parse_dst_cov_reading("TOTAL no prefix"), None);
        assert_eq!(parse_dst_cov_reading("TOTAL (lines: 150/200"), None);
        assert_eq!(parse_dst_cov_reading("TOTAL (lines: 150)"), None);
        assert_eq!(parse_dst_cov_reading("TOTAL (lines: bad/200)"), None);
        assert_eq!(parse_dst_cov_reading("TOTAL (lines: 150/bad)"), None);
        assert_eq!(parse_dst_cov_reading("TOTAL (lines: 201/200)"), None);

        assert!(
            parse_surviving_mutant_witness(
                "CAUGHT ok\nMISSED   \nMISSED crates/symbiote-kernel/src/lib.rs:1:1: x\n",
                ""
            )
            .is_some()
        );
        assert!(
            parse_surviving_mutant_witness("", "MISSED apps/symbiote/src/watch.rs:2:2: y")
                .is_some()
        );
        assert!(parse_surviving_mutant_witness("MISSED generic.rs:1:1: z", "").is_some());
        assert!(parse_surviving_mutant_witness("MISSED \x07", "").is_none());
        assert!(parse_surviving_mutant_witness("CAUGHT all", "").is_none());
        assert!(
            parse_surviving_mutant_witness_with_fallback("MISSED generic.rs:1:1", "", "", None)
                .is_none()
        );
        assert!(extract_mutant_crate_name_with_fallback("crates/symbiote-babl", "").is_some());
        assert!(extract_mutant_crate_name_with_fallback("crates/BAD/src/lib.rs", "").is_none());

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn plan_cycle_passes_and_rehydration_handle_continuous_states() {
    let checked = (|| -> Option<()> {
        let r0 = DstCovReading::try_new(150, 200)?;
        // Plan cycle passes across single-pass, continuous, exhausted cursor, and max_passes=4
        let mut opts = make_watch_options(None, None)?;
        opts.max_passes = WatchMaxPasses::const_new::<4>();
        let fresh_state = CommitExplorationState::default();
        assert_eq!(
            plan_cycle_passes(&opts, &fresh_state),
            vec![
                WatchPassKind::StaticVerify,
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );
        opts.exploration_mode = WatchExplorationMode::Continuous;
        opts.max_passes = WatchMaxPasses::const_new::<2>();
        let verified_state = CommitExplorationState {
            next_seed: MAX_SEED_CURSOR + 1,
            completed_windows: 1,
            consecutive_harness_failures: 0,
            last_cov_reading: Some(r0),
            static_verified: true,
            last_event_id: None,
        };
        assert_eq!(plan_cycle_passes(&opts, &verified_state), []);
        opts.max_passes = WatchMaxPasses::const_new::<1>();
        assert_eq!(plan_cycle_passes(&opts, &verified_state), []);
        let halted_state = CommitExplorationState {
            next_seed: 0,
            completed_windows: 0,
            consecutive_harness_failures: MAX_CONSECUTIVE_HARNESS_FAILURES,
            last_cov_reading: None,
            static_verified: true,
            last_event_id: None,
        };
        opts.max_passes = WatchMaxPasses::const_new::<4>();
        assert_eq!(plan_cycle_passes(&opts, &halted_state), []);

        let (cont_records_v1, _) = parse_and_replay_signal_log(include_str!(
            "../../../../apps/symbiote/tests/fixtures/watch_continuous_signal_log_v1.jsonl"
        ))
        .ok()?;
        let (cont_records_v2, _) = parse_and_replay_signal_log(include_str!(
            "../../../../apps/symbiote/tests/fixtures/watch_continuous_signal_log_v2.jsonl"
        ))
        .ok()?;
        let oid = GitOid::try_new(OID_A).ok()?;
        for cont_records in [cont_records_v1, cont_records_v2] {
            let states = rehydrate_commit_states(&cont_records);
            let s = states.get(&oid)?;
            assert_eq!(s.next_seed, 20);
            assert_eq!(s.completed_windows, 2);
            assert!(s.static_verified);
            assert_eq!(s.last_cov_reading, Some(r0));
            let reversed: Vec<SignalLogRecord> = cont_records.into_iter().rev().collect();
            let rev_states = rehydrate_commit_states(&reversed);
            assert_eq!(rev_states.get(&oid)?.next_seed, 20);
        }

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_continuous_empty_idle_plan_skips_pinning() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("continuous-empty");
        let scratch = dir.join("scratch");
        let log_file = dir.join("cont.jsonl");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(87)?);
        let interrupt = AtomicBool::new(false);

        let mut opts_empty = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?),
        )?;
        opts_empty.exploration_mode = WatchExplorationMode::Continuous;
        opts_empty.max_passes = WatchMaxPasses::const_new::<1>();
        opts_empty.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<2>());
        let mut r_empty = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_empty.push_ok(&format!("{OID_A}\n"));
        r_empty.push_worktree_add_ok();
        r_empty.push_ok("verify ok");
        r_empty.push_ok(&format!("{OID_A}\n"));
        r_empty.push_ok("");
        r_empty.push_ok("");
        let rep_empty = execute_watch_with_ports(
            &opts_empty,
            &mut r_empty,
            &clock,
            &temp_id,
            &drain,
            &interrupt,
        )
        .ok()?;
        assert_eq!(rep_empty.commits_evaluated, 1);
        assert_eq!(rep_empty.cycles_executed, 2);
        assert_eq!(rep_empty.cleaned_worktrees, 1);

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_continuous_probes_detect_plateaus_and_surviving_mutants() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("continuous-probes");
        let scratch = dir.join("scratch");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(88)?);
        let interrupt = AtomicBool::new(false);

        let log_file2 = dir.join("cont2.jsonl");
        let mut opts_probes = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(log_file2.to_string_lossy().into_owned()).ok()?),
        )?;
        opts_probes.exploration_mode = WatchExplorationMode::Continuous;
        opts_probes.max_passes = WatchMaxPasses::const_new::<2>();
        opts_probes.cov_probe_every = Some(WatchProbeCadence::const_new::<1>());
        opts_probes.mutants_probe_every = Some(WatchProbeCadence::const_new::<1>());
        opts_probes.max_window_budget_ms = Some(WatchWindowBudgetMs::const_new::<500>());
        opts_probes.cycle_limit = WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<4>());

        let mut r_probes = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_worktree_add_ok();
        r_probes.push_ok("verify ok");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("dst ok");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("cov unparseable");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_fail(2, "generic mutant failure");

        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("dst ok");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("TOTAL 75% 80% 75% (lines: 150/200)\n");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_step(ScriptedStep::Output {
            exit: ProcessExit::Exited(ExitCode::new(2)),
            stdout: "MISSED crates/symbiote-babl/src/lib.rs:5:1: op\n".to_owned(),
            stderr: String::new(),
            create_wt_dir: false,
        });

        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("dst ok");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("TOTAL 80% 80% 80% (lines: 160/200)\n");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("all mutants caught");

        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("dst ok");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("TOTAL 80% 80% 80% (lines: 160/200)\n");
        r_probes.push_ok(&format!("{OID_A}\n"));
        r_probes.push_ok("all mutants caught");
        r_probes.push_ok("");
        r_probes.push_ok("");

        let rep_probes = execute_watch_with_ports(
            &opts_probes,
            &mut r_probes,
            &clock,
            &temp_id,
            &drain,
            &interrupt,
        )
        .ok()?;
        let exp = rep_probes.exploration.as_ref()?;
        assert_eq!(exp.seed_windows_executed, 4);
        assert_eq!(exp.coverage_plateaus_detected, 1);
        assert_eq!(exp.surviving_mutants_detected, 1);
        assert_eq!(rep_probes.cleaned_worktrees, 1);

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_enforces_cycle_budget_and_propagates_timeout_log_errors() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("budget-exhaustion");
        let scratch = dir.join("scratch");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(89)?);
        let interrupt = AtomicBool::new(false);

        let mut opts_budget = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(dir.join("b.jsonl").to_string_lossy().into_owned()).ok()?),
        )?;
        opts_budget.max_window_budget_ms = Some(WatchWindowBudgetMs::const_new::<20>());
        let mut r_b = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_b.push_ok(&format!("{OID_A}\n"));
        r_b.push_worktree_add_ok();
        r_b.push_ok("verify ok");
        r_b.push_ok(&format!("{OID_A}\n"));
        r_b.push_ok("");
        r_b.push_ok("");
        let rep_b =
            execute_watch_with_ports(&opts_budget, &mut r_b, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(rep_b.passes[1].outcome, WatchPassOutcome::TimedOut);

        let budget_err_log = dir.join("budget_err.jsonl");
        let mut opts_budget_err = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(budget_err_log.to_string_lossy().into_owned()).ok()?),
        )?;
        opts_budget_err.max_window_budget_ms = Some(WatchWindowBudgetMs::const_new::<20>());
        let mut inner_b = ScriptedWatchRunner::new(Arc::clone(&clock));
        inner_b.push_ok(&format!("{OID_A}\n"));
        inner_b.push_worktree_add_ok();
        inner_b.push_ok("verify ok");
        inner_b.push_ok(&format!("{OID_A}\n"));
        inner_b.push_ok("");
        inner_b.push_ok("");
        let mut swap_runner =
            SwapToDirRunner { inner: inner_b, swap_path: budget_err_log, swapped: false };
        assert!(
            execute_watch_with_ports(
                &opts_budget_err,
                &mut swap_runner,
                &clock,
                &temp_id,
                &drain,
                &interrupt,
            )
            .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn exhaustive_witness_encoding_round_trips_every_variant_and_metadata_list() {
    let checked = (|| -> Option<()> {
        let e1 = EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?;
        let oid = GitOid::try_new(OID_A).ok()?;
        let summary = SignalSummary::try_new("witness round trip".to_owned()).ok()?;
        let sim_tag = RequirementTag::parse(WATCH_DST_FAILURE_TAG).ok()?;
        let crate_name = CrateName::try_new("symbiote-sim".to_owned()).ok()?;
        let digest = ArtifactDigest::sha256_from_bytes(b"watch output bytes").ok()?;
        let mutant =
            MutantSpec::try_new("crates/symbiote-sim/src/lib.rs:9:1: op".to_owned()).ok()?;
        let rule_id = RuleId::try_new("R-WATCH-01".to_owned()).ok()?;

        let witnesses = [
            ReproWitness::DstSeed { seed: 3, scenario: sim_tag.clone(), artifact_digest: None },
            ReproWitness::DstSeed {
                seed: 42,
                scenario: sim_tag.clone(),
                artifact_digest: Some(digest.clone()),
            },
            ReproWitness::SurvivingMutant {
                mutant: mutant.clone(),
                target_crate: crate_name.clone(),
                artifact_digest: None,
            },
            ReproWitness::SurvivingMutant {
                mutant,
                target_crate: crate_name.clone(),
                artifact_digest: Some(digest.clone()),
            },
            ReproWitness::HistoricalBacktest {
                fix_commit: oid.clone(),
                pre_fix_caught: true,
                post_fix_false_positives: 0,
                detector_rule: rule_id,
            },
            ReproWitness::ArtifactEvidence { digest },
        ];

        for witness in &witnesses {
            let witness_json = encode_repro_witness_json(witness);
            let round_tripped_witness: ReproWitness = serde_json::from_value(witness_json).ok()?;
            assert_eq!(&round_tripped_witness, witness);

            let event = parse_signal_event_params(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::DstSweep,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::try_new(vec![crate_name.clone()]).ok()?,
                linked_tags: LinkedTags::try_new(vec![sim_tag.clone()]).ok()?,
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: summary.clone(),
                    target_layer: Some(PreventionLayer::Evaluation),
                    witness: Some(witness.clone()),
                }),
            })
            .ok()?;

            let encoded = encode_observation_record_json(
                e1,
                &event,
                &summary,
                PreventionLayer::Evaluation,
                Some(witness),
                None,
                None,
            );
            let expected_record = SignalLogRecord {
                format_version: WatchLogFormatVersion::CURRENT,
                event_id: e1,
                event: event.clone(),
                seed_window: None,
                coverage_reading: None,
            };
            let encoded_val: serde_json::Value = serde_json::from_str(&encoded).ok()?;
            let expected_val = serde_json::to_value(&expected_record).ok()?;
            assert_eq!(encoded_val, expected_val);

            let (replayed, log) = parse_and_replay_signal_log(&encoded).ok()?;
            assert_eq!(replayed.len(), 1);
            assert_eq!(log.len(), 1);
            assert_eq!(replayed[0], expected_record);
        }

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn dst_failure_parser_handles_single_seed_whole_window_bounds_and_malformed_lines() {
    let checked = (|| -> Option<()> {
        let single_line = "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true \
            replay=\"cargo xtask dst --profile bounded --start-seed 3 --seeds 1 --trials 8\" \
            error=Oracle";
        let single = parse_dst_failure_line(single_line)?;
        assert_eq!(single.track, "power_loss");
        assert_eq!(single.scope, DstFailureScope::SingleSeed { seed: 3, repeats: true });
        assert_eq!(single.trials.get(), 8);
        assert_eq!(single.seed(), 3);
        assert!(single.format_summary_detail(None).contains("seed=3"));
        let digest = ArtifactDigest::sha256_from_bytes(b"dst log").ok()?;
        let single_detail = single.format_summary_detail(Some(&digest));
        assert!(single_detail.contains(digest.as_str()));
        assert!(single.to_repro_witness(Some(digest.clone())).is_some());
        assert!(single.to_repro_witness_with_tag("not-a-tag", None).is_none());

        let window_line = "  DST-FAILURE track=continuous_sweep start_seed=5000 seeds=25 trials=4 \
            replay=\"cargo xtask dst --profile bounded --start-seed 5000 --seeds 25 --trials 4\" \
            error=MinFaults";
        let window = parse_dst_failure_line(window_line)?;
        assert_eq!(window.track, "continuous_sweep");
        assert_eq!(
            window.scope,
            DstFailureScope::WholeWindow { start_seed: 5000, seeds: NonZeroU32::new(25)? }
        );
        assert_eq!(window.seed(), 5000);
        let window_detail = window.format_summary_detail(Some(&digest));
        assert!(window_detail.contains("start_seed=5000 seeds=25"));
        assert!(window_detail.contains(digest.as_str()));

        // Reject every malformed variation cleanly.
        for bad in [
            "Compiling symbiote-sim v0.0.0",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"unclosed error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"   \" error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\x07\" error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\" missing_err",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\" error=\x07",
            "DST-FAILURE badtoken seed=3 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track= seed=3 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=bad\x07 seed=3 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=bad trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t start_seed=bad seeds=5 trials=8 replay=\"cmd\" error=E",
            "DST-FAILURE track=t start_seed=1 seeds=0 trials=8 replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 trials=0 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 trials=8 repeats=maybe replay=\"cmd\" error=E",
            "DST-FAILURE track=t extra=1 seed=1 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 start_seed=1 seeds=2 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 trials=8 replay=\"cmd\" error=E",
            "DST-FAILURE seed=1 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 repeats=true replay=\"cmd\" error=E",
        ] {
            assert_eq!(parse_dst_failure_line(bad), None, "unexpectedly parsed: {bad}");
        }

        // Deduplication across stdout and stderr, plus MAX_PARSED_DST_FAILURES cap.
        let combined = format!("{single_line}\n{window_line}\n");
        let parsed = parse_dst_failure_records(&combined, single_line);
        assert_eq!(parsed.len(), 2);
        let witnesses = parse_dst_failure_witnesses(&combined, single_line);
        assert_eq!(witnesses.len(), 2);
        assert_eq!(parse_dst_failure_witnesses_with_tag(&combined, "", "invalid", None), []);

        let mut many = String::new();
        for seed in 0..=(MAX_PARSED_DST_FAILURES + 5) {
            let line = format!(
                "DST-FAILURE track=t seed={seed} trials=1 repeats=true replay=\"cmd {seed}\" error=E\n"
            );
            many.push_str(&line);
        }
        assert_eq!(parse_dst_failure_records(&many, "").len(), MAX_PARSED_DST_FAILURES);

        let witness_check: DstFailureWitness = single;
        assert_eq!(witness_check.seed(), 3);

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn pass_output_bounding_preserves_head_and_tail_diagnostics() {
    let checked = (|| -> Option<()> {
        let oid = GitOid::try_new(OID_A).ok()?;

        assert_eq!(bounded_output_split_budgets(10, 20), None);
        assert_eq!(bounded_output_split_budgets(20, 20), None);
        let (h, t) = bounded_output_split_budgets(100, 20)?;
        assert_eq!(h + 20 + t, 100);
        assert!(t >= h);

        assert_eq!(
            watch_artifacts_dir(Path::new("signals.jsonl")),
            PathBuf::from(".").join(WATCH_ARTIFACTS_DIR_NAME)
        );

        let both = format_bounded_pass_output(
            WatchPassKind::DstSweep,
            &oid,
            "stdout text",
            "stderr text",
            Some("ignored detail"),
            MAX_WATCH_PASS_OUTPUT_BYTES,
        );
        let both_str = String::from_utf8(both).ok()?;
        assert!(both_str.contains("=== stdout ==="));
        assert!(both_str.contains("=== stderr ==="));

        let detail_only = format_bounded_pass_output(
            WatchPassKind::StaticVerify,
            &oid,
            "",
            "",
            Some("spawn failed"),
            MAX_WATCH_PASS_OUTPUT_BYTES,
        );
        assert!(String::from_utf8(detail_only).ok()?.contains("=== detail ==="));

        let empty_all = format_bounded_pass_output(
            WatchPassKind::StaticVerify,
            &oid,
            "",
            "",
            None,
            MAX_WATCH_PASS_OUTPUT_BYTES,
        );
        assert!(!String::from_utf8(empty_all).ok()?.contains("=== detail ==="));

        let huge_stderr = format!("{}DST-FAILURE-TAIL", "x".repeat(500));
        let bounded =
            format_bounded_pass_output(WatchPassKind::DstSweep, &oid, "", &huge_stderr, None, 128);
        assert!(bounded.len() <= 128);
        let bounded_str = String::from_utf8(bounded).ok()?;
        assert!(bounded_str.contains("...[truncated]..."));
        assert!(bounded_str.contains("DST-FAILURE-TAIL"));

        let tiny = format_bounded_pass_output(WatchPassKind::DstSweep, &oid, "", "abcdef", None, 8);
        assert!(tiny.len() <= 8);

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn pass_output_artifact_persistence_enforces_atomic_sha256_contracts() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("pass-output-artifacts");
        let log_file = dir.join("signals.jsonl");
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(111)?);
        assert_eq!(watch_artifacts_dir(&log_file), dir.join(WATCH_ARTIFACTS_DIR_NAME));

        let payload = b"=== stderr ===\nDST-FAILURE track=power_loss\n".to_vec();
        let digest = persist_pass_output_artifact(&log_file, &temp_id, &payload).ok()?;
        assert!(digest.as_str().starts_with("sha256:"));
        assert_eq!(
            persist_pass_output_artifact(&log_file, &temp_id, &payload).ok(),
            Some(digest.clone())
        );
        let readonly = FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file));
        assert_eq!(readonly.get(&digest), ArtifactLookup::Available(payload));

        let blocker = dir.join("blocker");
        fs::write(&blocker, "not a dir").ok()?;
        assert!(persist_pass_output_artifact(&blocker.join("s.jsonl"), &temp_id, b"hi").is_err());
        let oversized = vec![b'a'; MAX_WATCH_PASS_OUTPUT_BYTES + 1];
        assert!(persist_pass_output_artifact(&log_file, &temp_id, &oversized).is_err());

        let mut ok_art_w = FailWriter(false);
        assert!(write_artifact_bytes(&mut ok_art_w, b"ok").is_ok());
        let mut bad_art_w = FailWriter(true);
        assert!(write_artifact_bytes(&mut bad_art_w, b"ok").is_err());
        assert!(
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
        let pinned_tmp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(113)?);
        let d_col = ArtifactDigest::sha256_from_bytes(b"collide").ok()?;
        let col_tmp = watch_artifacts_dir(&log_file)
            .join(format!(".{}-113-1.tmp", d_col.storage_file_name()));
        fs::write(&col_tmp, "exists").ok()?;
        assert!(persist_pass_output_artifact(&log_file, &pinned_tmp, b"collide").is_err());
        assert_eq!(fs::read_to_string(&col_tmp).ok().as_deref(), Some("exists"));
        assert!(
            persist_pass_output_artifact_with_io(
                &log_file,
                &temp_id,
                b"wf",
                MAX_WATCH_PASS_OUTPUT_BYTES,
                ArtifactDigest::sha256_from_bytes,
                |_, _| Err(RunnerError::Io { operation: "w", detail: "fail".to_owned() }),
                |_| Ok(()),
            )
            .is_err()
        );
        assert!(
            persist_pass_output_artifact_with_io(
                &log_file,
                &temp_id,
                b"sf",
                MAX_WATCH_PASS_OUTPUT_BYTES,
                ArtifactDigest::sha256_from_bytes,
                write_artifact_bytes_file,
                |_| Err(io::Error::other("sync")),
            )
            .is_err()
        );
        let d_ren = ArtifactDigest::sha256_from_bytes(b"rename-fail").ok()?;
        fs::create_dir_all(watch_artifacts_dir(&log_file).join(d_ren.storage_file_name())).ok()?;
        assert!(persist_pass_output_artifact(&log_file, &temp_id, b"rename-fail").is_err());

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn pass_summary_clamping_and_artifact_collection_fallbacks_enforce_invariants() {
    let checked = (|| -> Option<()> {
        let oid = GitOid::try_new(OID_A).ok()?;
        let digest = ArtifactDigest::sha256_from_bytes(b"fallback bytes").ok()?;

        // Summary formatting: None, control-only, non-ASCII, and >512-byte clamping.
        let s_none =
            format_pass_summary(WatchPassKind::StaticVerify, WatchPassOutcome::Passed, &oid, None);
        let s_ctrl = format_pass_summary(
            WatchPassKind::StaticVerify,
            WatchPassOutcome::HarnessFailed,
            &oid,
            Some("\x07"),
        );
        assert_eq!(s_none.as_str().replace("passed", "harness_failed"), s_ctrl.as_str());
        let long_detail = "é".repeat(400);
        let s_long = format_pass_summary(
            WatchPassKind::DstSweep,
            WatchPassOutcome::OracleFailed,
            &oid,
            Some(&long_detail),
        );
        assert!(s_long.as_str().len() <= MAX_SIGNAL_SUMMARY_BYTES);
        assert!(s_long.as_str().contains("\\u{e9}"));
        assert!(!s_long.as_str().ends_with('\\'));
        let s_box = format_pass_summary(
            WatchPassKind::StaticVerify,
            WatchPassOutcome::HarnessFailed,
            &oid,
            Some("  \t╭── café │ 😀 \u{85} ──╯\n"),
        );
        assert!(
            s_box.as_str().contains("\\u{256d}\\u{2500}\\u{2500} caf\\u{e9} \\u{2502} \\u{1f600}")
        );
        assert!(s_box.as_str().ends_with("\\u{2500}\\u{2500}\\u{256f}"));
        let prefix_len = s_none.as_str().replace("passed", "harness_failed").len() + 2;
        let boundary_detail =
            format!("{}éZ", "a".repeat(MAX_SIGNAL_SUMMARY_BYTES - prefix_len - 3));
        let s_boundary = format_pass_summary(
            WatchPassKind::StaticVerify,
            WatchPassOutcome::HarnessFailed,
            &oid,
            Some(&boundary_detail),
        );
        assert_eq!(s_boundary.as_str().len(), MAX_SIGNAL_SUMMARY_BYTES - 3);
        assert!(!s_boundary.as_str().contains("\\u{"));

        // Pure artifact collection edge cases (invalid tag fallback, failed with None detail & None digest).
        let state = CommitExplorationState::default();
        let dst_line =
            "DST-FAILURE track=power_loss seed=9 trials=2 repeats=false replay=\"cmd\" error=E";
        let fallback_art = collect_pass_artifacts_with_tag(
            WatchPassKind::DstSweep,
            WatchPassOutcome::OracleFailed,
            None,
            "",
            dst_line,
            None,
            Some(&digest),
            "invalid-tag",
            &state,
        );
        assert_eq!(fallback_art.signals.len(), 1);
        assert!(matches!(
            fallback_art.signals[0].witness,
            Some(ReproWitness::ArtifactEvidence { .. })
        ));

        let no_digest_art = collect_pass_artifacts_with_tag(
            WatchPassKind::DstSweep,
            WatchPassOutcome::HarnessFailed,
            None,
            "",
            "build failed",
            None,
            None,
            WATCH_DST_FAILURE_TAG,
            &state,
        );
        assert_eq!(no_digest_art.signals.len(), 1);
        assert_eq!(no_digest_art.signals[0].witness, None);

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn finished_window_receipt_parser_and_nonzero_classifier_fail_closed() {
    let checked = (|| -> Option<()> {
        let valid_line = "  dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: power_loss)  ";
        let parsed = parse_dst_finished_window_receipt_line(valid_line)?;
        assert_eq!(
            parsed,
            DstFinishedWindowReceipt {
                track_count: NonZeroU32::new(32)?,
                start_seed: 5000,
                seeds: NonZeroU32::new(25)?,
                trials: NonZeroU8::new(8)?,
            }
        );

        for bad in [
            "dst: incomplete start_seed=5000 seeds=25 trials=8: 1/32 seed-window tracks finished",
            "dst: all 32 seed-window tracks passed start_seed=5000 seeds=25 trials=8",
            "dst: all 0 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: a)",
            "dst: all abc seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: a",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed:   )",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 (failed: a\x07)",
            "dst: all 32 seed-window tracks finished (failed: a)",
            "dst: all 32 seed-window tracks finished  (failed: a)",
            "dst: all 32 seed-window tracks finished bad=5000 seeds=25 trials=8 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=bad seeds=25 trials=8 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 bad=25 trials=8 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=0 trials=8 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 bad=8 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=0 (failed: a)",
            "dst: all 32 seed-window tracks finished start_seed=5000 seeds=25 trials=8 extra=1 (failed: a)",
        ] {
            assert_eq!(
                parse_dst_finished_window_receipt_line(bad),
                None,
                "unexpectedly parsed: {bad}"
            );
        }

        let w_match = SeedWindow::try_new(5000, SeedCount::const_new::<25>())?;
        let w_other_start = SeedWindow::try_new(5001, SeedCount::const_new::<25>())?;
        let w_other_count = SeedWindow::try_new(5000, SeedCount::const_new::<10>())?;
        assert!(has_dst_finished_window_receipt(valid_line, "", w_match));
        assert!(has_dst_finished_window_receipt("", valid_line, w_match));
        assert!(!has_dst_finished_window_receipt(valid_line, "", w_other_start));
        assert!(!has_dst_finished_window_receipt(valid_line, "", w_other_count));
        assert!(!has_dst_finished_window_receipt("no receipt", "", w_match));

        let dst_witness = "DST-FAILURE track=power_loss seed=5003 trials=8 repeats=true replay=\"cmd\" error=Oracle";
        assert_eq!(
            classify_nonzero_pass_outcome(
                WatchPassKind::DstSweep,
                Some(w_match),
                valid_line,
                dst_witness
            ),
            WatchPassOutcome::OracleFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstSweep, Some(w_match), valid_line, ""),
            WatchPassOutcome::HarnessFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstSweep, Some(w_match), "", dst_witness),
            WatchPassOutcome::HarnessFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstSweep, None, valid_line, dst_witness),
            WatchPassOutcome::HarnessFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(
                WatchPassKind::DstMutantsProbe,
                None,
                "MISSED crates/symbiote-babl/src/lib.rs:1:1: op",
                ""
            ),
            WatchPassOutcome::OracleFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstMutantsProbe, None, "", "build error"),
            WatchPassOutcome::HarnessFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::StaticVerify, None, "", "lint failed"),
            WatchPassOutcome::HarnessFailed
        );
        assert_eq!(
            classify_nonzero_pass_outcome(WatchPassKind::DstCovProbe, None, "", "cov failed"),
            WatchPassOutcome::HarnessFailed
        );

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn execute_watch_emits_multiple_dst_failure_witnesses_and_propagates_artifact_store_errors() {
    let checked = (|| -> Option<()> {
        let dir = fresh_temp_dir("dst-multi-witness");
        let scratch = dir.join("scratch");
        let log_file = dir.join("signals.jsonl");
        let clock = Arc::new(ManualClock::new());
        let drain = ManualDrainWait::new(Arc::clone(&clock));
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(112)?);
        let interrupt = AtomicBool::new(false);

        let mut opts = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?),
        )?;
        opts.cycle_limit = WatchCycleLimit::Once;

        let dst_stdout = "dst: all 32 seed-window tracks finished start_seed=0 seeds=25 trials=8 (failed: continuous_sweep, power_loss)\n";
        let dst_stderr = concat!(
            "   Compiling symbiote-sim v0.0.0\n",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd 3\" error=Oracle\n",
            "DST-FAILURE track=continuous_sweep start_seed=0 seeds=25 trials=8 replay=\"cmd win\" error=MinFaults\n",
        );
        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_worktree_add_ok();
        runner.push_ok("verify ok");
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_step(ScriptedStep::Output {
            exit: ProcessExit::Exited(ExitCode::new(1)),
            stdout: dst_stdout.to_owned(),
            stderr: dst_stderr.to_owned(),
            create_wt_dir: false,
        });
        runner.push_ok("");
        runner.push_ok("");

        let rep =
            execute_watch_with_ports(&opts, &mut runner, &clock, &temp_id, &drain, &interrupt)
                .ok()?;
        assert_eq!(rep.signals_emitted, 3);
        assert_eq!(rep.passes[1].outcome, WatchPassOutcome::OracleFailed);
        let (records, log) = load_signal_log(&log_file).ok()?;
        assert_eq!(records.len(), 3);
        assert_eq!(log.len(), 3);
        assert!(records[1].seed_window.is_none());
        assert_eq!(records[2].seed_window, SeedWindow::try_new(0, SeedCount::const_new::<25>()));

        // Artifact store failure (artifacts path is a regular file) propagates cleanly on Failed pass.
        let art_parent = dir.join("art-blocked");
        fs::create_dir_all(&art_parent).ok()?;
        fs::write(art_parent.join(WATCH_ARTIFACTS_DIR_NAME), "not a dir").ok()?;
        let opts_err = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(
                SignalLogPath::try_new(art_parent.join("s.jsonl").to_string_lossy().into_owned())
                    .ok()?,
            ),
        )?;
        let mut r_err = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_err.push_ok(&format!("{OID_A}\n"));
        r_err.push_worktree_add_ok();
        r_err.push_fail(1, "verify failed");
        r_err.push_ok("");
        r_err.push_ok("");
        assert!(
            execute_watch_with_ports(&opts_err, &mut r_err, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn watch_dst_sweep_scope_and_build_cache_lifecycle_enforce_reuse_and_single_slot_invariants() {
    let checked = (|| -> Option<()> {
        for &scope in WatchDstSweepScope::members() {
            assert_eq!(WatchDstSweepScope::parse(scope.as_str()), Ok(scope));
        }
        assert!(WatchDstSweepScope::parse("bogus").is_err());
        assert_eq!(WatchDstSweepScope::for_completed_windows(0), WatchDstSweepScope::FullSuite);
        assert_eq!(
            WatchDstSweepScope::for_completed_windows(1),
            WatchDstSweepScope::SeedTracksOnly
        );
        assert!(!WatchDstSweepScope::FullSuite.uses_seed_tracks_only_flag());
        assert!(WatchDstSweepScope::SeedTracksOnly.uses_seed_tracks_only_flag());

        for &action in WatchBuildCacheAction::members() {
            assert_eq!(WatchBuildCacheAction::parse(action.as_str()), Ok(action));
        }
        assert!(WatchBuildCacheAction::parse("bogus").is_err());
        assert_eq!(plan_build_cache_action(None), WatchBuildCacheAction::PinFresh);
        assert_eq!(plan_build_cache_action(Some(true)), WatchBuildCacheAction::Reuse);
        assert_eq!(plan_build_cache_action(Some(false)), WatchBuildCacheAction::Replace);

        let dir = fresh_temp_dir("build-cache-lifecycle");
        let scratch = dir.join("scratch");
        fs::create_dir_all(&scratch).ok()?;
        let repo = WatchRepoPath::try_new(".".to_owned()).ok()?;
        let oid_a = GitOid::try_new(OID_A).ok()?;
        let oid_b = GitOid::try_new(OID_B).ok()?;
        let t10 = CliTimeoutSecs::const_new::<10>();
        let clock = Arc::new(ManualClock::new());
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(333)?);

        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        let mut cache = CommitBuildCache::empty();
        assert!(!cache.clear(&mut runner, &repo, t10));

        // PinFresh for OID_A
        runner.push_worktree_add_ok();
        let (first_wt, first_target, cleaned_a) = {
            let (pinned, cleaned) = cache
                .ensure_for_commit(&mut runner, &repo, &scratch, &oid_a, &temp_id, t10)
                .ok()?;
            (pinned.worktree_path().to_path_buf(), pinned.target_path().to_path_buf(), cleaned)
        };
        assert!(!cleaned_a);
        assert!(first_wt.exists());
        assert!(first_target.exists());

        // Reuse for OID_A -> zero extra git calls, identical directories
        let (reused_wt, reused_target, cleaned_reuse) = {
            let (pinned, cleaned) = cache
                .ensure_for_commit(&mut runner, &repo, &scratch, &oid_a, &temp_id, t10)
                .ok()?;
            (pinned.worktree_path().to_path_buf(), pinned.target_path().to_path_buf(), cleaned)
        };
        assert!(!cleaned_reuse);
        assert_eq!(reused_wt, first_wt);
        assert_eq!(reused_target, first_target);

        // Replace with OID_B -> clears OID_A first, then pins OID_B
        runner.push_ok("");
        runner.push_ok("");
        runner.push_worktree_add_ok();
        let (second_wt, second_target, cleaned_b) = {
            let (pinned, cleaned) = cache
                .ensure_for_commit(&mut runner, &repo, &scratch, &oid_b, &temp_id, t10)
                .ok()?;
            (pinned.worktree_path().to_path_buf(), pinned.target_path().to_path_buf(), cleaned)
        };
        assert!(cleaned_b);
        assert!(!first_wt.exists());
        assert!(!first_target.exists());
        assert!(second_wt.exists());
        assert!(second_target.exists());

        // Replace failure when pinning next commit still cleans the previous commit cleanly
        runner.push_ok("");
        runner.push_ok("");
        runner.push_fail(128, "worktree add failed");
        runner.push_ok("");
        runner.push_ok("");
        assert!(
            cache.ensure_for_commit(&mut runner, &repo, &scratch, &oid_a, &temp_id, t10).is_err()
        );
        assert!(!second_wt.exists());
        assert!(!second_target.exists());
        assert!(!cache.clear(&mut runner, &repo, t10));

        // Direct Drop of PinnedCommitWorktree removes directories even without explicit clear()
        runner.push_worktree_add_ok();
        let dropped_paths = {
            let pinned = symbiote_babl_runner::watch::pin_detached_worktree(
                &mut runner,
                &repo,
                &scratch,
                &oid_a,
                &temp_id,
                t10,
            )
            .ok()?;
            let pair = (pinned.worktree_path().to_path_buf(), pinned.target_path().to_path_buf());
            assert!(pair.0.exists() && pair.1.exists());
            pair
        };
        assert!(!dropped_paths.0.exists());
        assert!(!dropped_paths.1.exists());

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

mod append_signal_line_with_io {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::io::Write as _;

    use super::*;

    fn partial_write_then_fail(file: &mut fs::File, line: &str) -> Result<(), RunnerError> {
        drop(file.write_all(line.as_bytes()));
        Err(RunnerError::Io {
            operation: "write watch signal log",
            detail: "mid-write failure".to_owned(),
        })
    }

    static FAIL_FIRST_SYNC_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn fail_first_sync_then_ok(_file: &fs::File) -> io::Result<()> {
        if FAIL_FIRST_SYNC_COUNTER.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(io::Error::other("append sync failure"))
        } else {
            Ok(())
        }
    }

    #[test]
    fn rolls_back_failed_writes_and_syncs_and_fails_closed_on_rollback_failure() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-append-signal-line");

            // Empty path exercises empty parent filter + open error.
            let empty_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                Path::new(""),
                "{}",
                write_signal_line_file,
                |_| Ok(()),
            );
            assert!(matches!(
                empty_err,
                Err(RunnerError::Io { operation: "open watch signal log", .. })
            ));

            // Regular file blocker exercises parent directory creation error.
            let blocker = dir.join("blocker");
            fs::write(&blocker, b"x").ok()?;
            let parent_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &blocker.join("nested.jsonl"),
                "{}",
                write_signal_line_file,
                |_| Ok(()),
            );
            assert!(matches!(
                parent_err,
                Err(RunnerError::Io { operation: "create signal log parent directory", .. })
            ));

            // Nested non-existent parent dir creates parent cleanly and commits line.
            let nested = dir.join("sub").join("signals.jsonl");
            symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":1}",
                write_signal_line_file,
                |_| Ok(()),
            )
            .ok()?;
            let baseline = fs::read(&nested).ok()?;
            assert_eq!(baseline, b"{\"seq\":1}\n");

            // Partial mid-write failure rolls back file length cleanly to pre-append baseline.
            let mid_write_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"partial\":true",
                partial_write_then_fail,
                |_| Ok(()),
            );
            assert!(matches!(
                mid_write_err,
                Err(RunnerError::Io { operation: "write watch signal log", ref detail })
                    if detail.contains("mid-write failure")
            ));
            assert_eq!(fs::read(&nested).ok()?, baseline);

            // Sync failure followed by clean rollback sync restores pre-append baseline.
            FAIL_FIRST_SYNC_COUNTER.store(0, Ordering::SeqCst);
            let sync_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":2,\"unsynced\":true}",
                write_signal_line_file,
                fail_first_sync_then_ok,
            );
            assert!(matches!(
                sync_err,
                Err(RunnerError::Io { operation: "sync watch signal log", ref detail })
                    if detail.contains("append sync failure")
            ));
            assert_eq!(FAIL_FIRST_SYNC_COUNTER.load(Ordering::SeqCst), 2);
            assert_eq!(fs::read(&nested).ok()?, baseline);

            // Sync failure followed by rollback sync failure fails closed explicitly.
            let rollback_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":2,\"rollback_fail\":true}",
                write_signal_line_file,
                |_| Err(io::Error::other("persistent sync failure")),
            );
            assert!(matches!(
                rollback_err,
                Err(RunnerError::Io { operation: "rollback watch signal log", ref detail })
                    if detail.contains("rollback to 10 bytes failed")
                        && detail.contains("persistent sync failure")
            ));

            // Contended exclusive lock fails closed without modifying file.
            let lock_file =
                fs::OpenOptions::new().create(true).read(true).append(true).open(&nested).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lock_file, "hold lock").ok()?;
            let lock_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":2}",
                write_signal_line_file,
                |_| Ok(()),
            );
            assert!(matches!(lock_err, Err(RunnerError::SignalLogLocked { .. })));
            drop(held);
            assert_eq!(fs::read(&nested).ok()?, baseline);

            // Next valid append succeeds with exact expected lines.
            symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":2}",
                write_signal_line_file,
                |_| Ok(()),
            )
            .ok()?;
            assert_eq!(fs::read(&nested).ok()?, b"{\"seq\":1}\n{\"seq\":2}\n");

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn truncates_torn_tail_before_appending_and_fails_closed_on_tail_sync_error() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-append-signal-line-torn");
            let nested = dir.join("signals.jsonl");

            // Torn trailing line on disk: failing sync during tail truncation fails closed.
            fs::write(&nested, b"{\"seq\":1}\n{\"torn\":true").ok()?;
            let torn_sync_err = symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":2}",
                write_signal_line_file,
                |_| Err(io::Error::other("tail sync fail")),
            );
            assert!(matches!(
                torn_sync_err,
                Err(RunnerError::Io {
                    operation: "truncate torn watch signal log tail",
                    ref detail,
                }) if detail.contains("tail sync fail")
            ));

            // Torn trailing line on disk (even complete JSON missing `\n`) is truncated before append.
            fs::write(&nested, b"{\"seq\":1}\n{\"complete_no_newline\":true}").ok()?;
            symbiote_babl_runner::watch::append_signal_line_with_io(
                &nested,
                "{\"seq\":2}",
                write_signal_line_file,
                |_| Ok(()),
            )
            .ok()?;
            assert_eq!(fs::read(&nested).ok()?, b"{\"seq\":1}\n{\"seq\":2}\n");

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod load_signal_log {
    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    /// Bound to `spec/features/babl.feature` (`@BABL-26`).
    #[test]
    fn reads_committed_lines_ignores_uncommitted_tail_readonly_and_refuses_damaged_complete_lines()
    {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-load-signal-log");
            let missing = dir.join("missing.jsonl");
            let (empty_recs, empty_log) = load_signal_log(&missing).ok()?;
            assert_eq!(empty_recs.len(), 0);
            assert_eq!(empty_log.len(), 0);
            assert!(!missing.exists());

            assert!(matches!(
                load_signal_log(&dir),
                Err(RunnerError::Io { operation: "read watch signal log", .. })
            ));

            // Torn partial line is ignored read-only without modifying file bytes.
            let log_path = dir.join("signals.jsonl");
            let torn = &LOG[..LOG.len() - 20];
            fs::write(&log_path, torn).ok()?;
            let (torn_recs, torn_log) = load_signal_log(&log_path).ok()?;
            assert_eq!(torn_recs.len(), 1);
            assert_eq!(torn_log.len(), 1);
            assert_eq!(fs::read(&log_path).ok()?, torn.as_bytes());

            // Complete JSON line missing terminating newline is also dropped read-only.
            let no_nl = LOG.trim_end();
            fs::write(&log_path, no_nl).ok()?;
            let (no_nl_recs, _) = load_signal_log(&log_path).ok()?;
            assert_eq!(no_nl_recs.len(), 1);
            assert_eq!(fs::read(&log_path).ok()?, no_nl.as_bytes());

            // Invalid UTF-8 strictly inside torn tail is ignored; inside committed line fails closed.
            let first_line = LOG.lines().next()?;
            let mut bad_tail = format!("{first_line}\n").into_bytes();
            bad_tail.extend_from_slice(b"\xff\xfe");
            fs::write(&log_path, &bad_tail).ok()?;
            let (utf8_tail_recs, _) = load_signal_log(&log_path).ok()?;
            assert_eq!(utf8_tail_recs.len(), 1);

            fs::write(&log_path, b"\xff\xfe\n").ok()?;
            assert!(matches!(
                load_signal_log(&log_path),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));

            // Damaged JSON that DOES end with newline fails closed.
            fs::write(&log_path, format!("{first_line}\n{{damaged}}\n")).ok()?;
            assert!(matches!(
                load_signal_log(&log_path),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn loads_missing_existing_mixed_and_fails_on_io_or_invalid_content() {
        use symbiote_babl_runner::babl_f::BABLF_BACKTEST_PRODUCER_ID;
        use symbiote_runtime::encode_babl_signal_record;

        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("load-signal-log");
            let missing = dir.join("missing.jsonl");
            let (empty_recs, empty_log) = load_signal_log(&missing).ok()?;
            assert_eq!(empty_recs, Vec::new());
            assert!(empty_log.is_empty());

            // Directory path triggers I/O read failure.
            assert!(load_signal_log(&dir).is_err());

            // Existing mixed file replays both watch and babl-f records.
            let v2_watch =
                include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl");
            let mut tmp_log = symbiote_babl::SignalLog::with_defaults();
            let ev = parse_signal_event_params(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::SoftLimit,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: GitOid::try_new(OID_A).ok()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new("babl line".to_owned()).ok()?,
                    target_layer: Some(PreventionLayer::Evaluation),
                    witness: None,
                }),
            })
            .ok()?;
            let acc =
                tmp_log.admit(EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, 1).ok()?, ev).ok()?;
            let babl_line = encode_babl_signal_record(&acc);

            let log_path = dir.join("signals.jsonl");
            fs::write(&log_path, format!("{v2_watch}\n{babl_line}\n")).ok()?;
            let (recs, log) = load_signal_log(&log_path).ok()?;
            assert_eq!(recs.len(), 2);
            assert_eq!(log.len(), 3);

            fs::write(&log_path, "{corrupt}\n").ok()?;
            assert!(load_signal_log(&log_path).is_err());

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod repair_and_load_signal_log {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    /// Bound to `spec/features/babl.feature` (`@BABL-26`).
    #[test]
    fn truncates_and_syncs_torn_tails_under_lock_while_refusing_damaged_complete_lines() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-repair-load-signal-log");
            let missing = dir.join("missing.jsonl");
            let (empty_recs, empty_log) = repair_and_load_signal_log(&missing).ok()?;
            assert_eq!(empty_recs.len(), 0);
            assert_eq!(empty_log.len(), 0);
            assert!(!missing.exists());

            assert!(matches!(
                repair_and_load_signal_log(&dir),
                Err(RunnerError::Io { operation: "open watch signal log", .. })
            ));

            let log_path = dir.join("signals.jsonl");
            let first_line = LOG.lines().next()?;
            let expected_committed = format!("{first_line}\n");

            // Clean file succeeds without issuing any truncation sync.
            fs::write(&log_path, LOG).ok()?;
            let clean_syncs = Rc::new(Cell::new(0usize));
            let clean_syncs_ref = Rc::clone(&clean_syncs);
            let (clean_recs, _) = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    clean_syncs_ref.set(clean_syncs_ref.get() + 1);
                    Ok(())
                }),
                || repair_and_load_signal_log(&log_path),
            )
            .ok()?;
            assert_eq!(clean_recs.len(), 2);
            assert_eq!(clean_syncs.get(), 0);

            // Held writer lock fails closed without modifying torn tail on disk.
            let torn = &LOG[..LOG.len() - 20];
            fs::write(&log_path, torn).ok()?;
            let lf = fs::OpenOptions::new().read(true).append(true).open(&log_path).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold startup lock").ok()?;
            assert!(matches!(
                repair_and_load_signal_log(&log_path),
                Err(RunnerError::SignalLogLocked { .. })
            ));
            assert_eq!(fs::read(&log_path).ok()?, torn.as_bytes());
            drop(held);

            // Sync failure during torn-tail truncation fails closed.
            let sync_err = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("repair sync fail"))),
                || repair_and_load_signal_log(&log_path),
            );
            assert!(matches!(
                sync_err,
                Err(RunnerError::Io {
                    operation: "truncate torn watch signal log tail",
                    ref detail,
                }) if detail.contains("repair sync fail")
            ));

            // Truncated partial line is cut after last newline and synced durably.
            fs::write(&log_path, torn).ok()?;
            let syncs = Rc::new(Cell::new(0usize));
            let syncs_ref = Rc::clone(&syncs);
            let (repaired_recs, repaired_log) = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    syncs_ref.set(syncs_ref.get() + 1);
                    Ok(())
                }),
                || repair_and_load_signal_log(&log_path),
            )
            .ok()?;
            assert_eq!(repaired_recs.len(), 1);
            assert_eq!(repaired_log.len(), 1);
            assert_eq!(syncs.get(), 1);
            assert_eq!(fs::read_to_string(&log_path).ok()?, expected_committed);

            // Syntactically complete trailing JSON without `\n` is also dropped and truncated.
            fs::write(&log_path, LOG.trim_end()).ok()?;
            let (dropped_recs, _) = repair_and_load_signal_log(&log_path).ok()?;
            assert_eq!(dropped_recs.len(), 1);
            assert_eq!(fs::read_to_string(&log_path).ok()?, expected_committed);

            // Invalid UTF-8 in committed line fails closed.
            fs::write(&log_path, b"\xff\xfe\n").ok()?;
            assert!(matches!(
                repair_and_load_signal_log(&log_path),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));

            // Damaged JSON WITH terminating `\n` (even followed by a torn tail) fails closed
            // without mutating the file on disk.
            let damaged_with_torn = format!("{first_line}\n{{damaged}}\n{{\"torn\"");
            fs::write(&log_path, &damaged_with_torn).ok()?;
            assert!(matches!(
                repair_and_load_signal_log(&log_path),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));
            assert_eq!(fs::read_to_string(&log_path).ok()?, damaged_with_torn);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod emit_signal_record_from_parts {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    fn emit_basic(
        path: &Path,
        seq: &mut u64,
        oid: &GitOid,
        pass_status: (WatchPassKind, ClaimStatus),
        summary: &str,
        parents_tags: (Vec<EventId>, Vec<RequirementTag>),
    ) -> Result<EventId, RunnerError> {
        symbiote_babl_runner::watch::emit_signal_record_from_parts(
            path,
            seq,
            oid,
            pass_status.0,
            pass_status.1,
            summary.to_owned(),
            parents_tags.0,
            parents_tags.1,
            None,
            None,
            None,
        )
    }

    /// `T-BUG-WATCH-OVERFILLS-SIGNAL-LOG`: the watcher appends one signal more
    /// than a log may hold, and then no command can read the log.
    #[test]
    fn a_signal_written_to_a_full_log_makes_the_log_unreadable() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("full-signal-log");
            let path = dir.join("signals.jsonl");
            let oid = GitOid::try_new(OID_A).ok()?;
            let pass = (WatchPassKind::StaticVerify, ClaimStatus::Observed);
            let mut seq = 0;
            emit_basic(&path, &mut seq, &oid, pass, "ok", (vec![], vec![])).ok()?;

            // Fill the log with copies of that line up to one below the limit.
            let first = fs::read_to_string(&path).ok()?;
            assert_eq!(first.matches("\"seq\":1}").count(), 1, "{first}");
            let almost_full: String = (1..65_536)
                .map(|n| first.replace("\"seq\":1}", &format!("\"seq\":{n}}}")))
                .collect();
            fs::write(&path, almost_full).ok()?;

            emit_basic(&path, &mut seq, &oid, pass, "ok", (vec![], vec![])).ok()?;
            assert_eq!(seq, 65_536);
            assert_eq!(load_signal_log(&path).ok()?.0.len(), 65_536);

            let written = emit_basic(&path, &mut seq, &oid, pass, "ok", (vec![], vec![]));
            assert!(written.is_ok(), "{written:?}");
            assert_eq!(seq, 65_537);
            let read = load_signal_log(&path);
            assert!(
                matches!(read, Err(RunnerError::InvalidConfig { field: "signal_log", .. })),
                "{read:?}"
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_invalid_inputs_without_advancing_cursor() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-emit-parts");
            let log_file = dir.join("signals.jsonl");
            let oid = GitOid::try_new(OID_A).ok()?;
            let sim_tag = RequirementTag::parse(WATCH_DST_FAILURE_TAG).ok()?;
            let e1_ref = EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?;
            let ok_ps = (WatchPassKind::StaticVerify, ClaimStatus::Observed);

            let mut max_seq = i64::MAX as u64;
            assert!(
                emit_basic(&log_file, &mut max_seq, &oid, ok_ps, "ok", (vec![], vec![])).is_err()
            );
            assert_eq!(max_seq, i64::MAX as u64);

            let mut seq = 0u64;
            assert!(emit_basic(&log_file, &mut seq, &oid, ok_ps, "", (vec![], vec![])).is_err());
            assert!(
                emit_basic(&log_file, &mut seq, &oid, ok_ps, "ok", (vec![e1_ref, e1_ref], vec![]))
                    .is_err()
            );
            assert!(
                emit_basic(
                    &log_file,
                    &mut seq,
                    &oid,
                    ok_ps,
                    "ok",
                    (vec![], vec![sim_tag.clone(), sim_tag]),
                )
                .is_err()
            );
            assert!(
                emit_basic(
                    &log_file,
                    &mut seq,
                    &oid,
                    (WatchPassKind::StaticVerify, ClaimStatus::Accepted),
                    "ok",
                    (vec![], vec![]),
                )
                .is_err()
            );
            assert!(
                emit_basic(Path::new(""), &mut seq, &oid, ok_ps, "ok", (vec![], vec![])).is_err()
            );
            assert_eq!(seq, 0);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rolls_back_failed_syncs_and_keeps_seq_parity_without_duplicate_event_ids() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-emit-parts-rb");
            let log_file = dir.join("signals.jsonl");
            let oid = GitOid::try_new(OID_A).ok()?;
            let sim_tag = RequirementTag::parse(WATCH_DST_FAILURE_TAG).ok()?;
            let e1_ref = EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?;
            let mut seq = 0u64;

            let e1 = emit_basic(
                &log_file,
                &mut seq,
                &oid,
                (WatchPassKind::StaticVerify, ClaimStatus::Observed),
                "first ok",
                (vec![], vec![sim_tag.clone()]),
            )
            .ok()?;
            assert_eq!(seq, 1);
            assert_eq!(e1, e1_ref);
            let bytes_after_e1 = fs::read(&log_file).ok()?;

            let calls = Rc::new(Cell::new(0usize));
            let calls_ref = Rc::clone(&calls);
            let rolled_back = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    let n = calls_ref.get();
                    calls_ref.set(n + 1);
                    if n == 0 {
                        Err(io::Error::other("injected append sync failure"))
                    } else {
                        Ok(())
                    }
                }),
                || {
                    emit_basic(
                        &log_file,
                        &mut seq,
                        &oid,
                        (WatchPassKind::DstSweep, ClaimStatus::Observed),
                        "failed sync",
                        (vec![e1], vec![]),
                    )
                },
            );
            assert!(matches!(
                rolled_back,
                Err(RunnerError::Io { operation: "sync watch signal log", ref detail })
                    if detail.contains("injected append sync failure")
            ));
            assert_eq!(calls.get(), 2);
            assert_eq!(seq, 1);
            assert_eq!(fs::read(&log_file).ok()?, bytes_after_e1);

            let w = SeedWindow::try_new(0, SeedCount::const_new::<10>())?;
            let cov = DstCovReading::try_new(10, 20)?;
            let e2 = symbiote_babl_runner::watch::emit_signal_record_from_parts(
                &log_file,
                &mut seq,
                &oid,
                WatchPassKind::DstSweep,
                ClaimStatus::Observed,
                "second ok".to_owned(),
                vec![e1],
                vec![sim_tag],
                None,
                Some(w),
                Some(cov),
            )
            .ok()?;
            assert_eq!(seq, 2);
            assert_eq!(*e2.seq(), 2);

            let (records, log) = load_signal_log(&log_file).ok()?;
            assert_eq!(records.len(), 2);
            assert_eq!(log.len(), 2);
            assert_eq!(records[0].event_id, e1);
            assert_eq!(records[1].event_id, e2);
            assert_eq!(records[1].seed_window, Some(w));
            assert_eq!(records[1].coverage_reading, Some(cov));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_when_rollback_sync_also_fails() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-emit-parts-rb-fail");
            let log_file = dir.join("signals.jsonl");
            let oid = GitOid::try_new(OID_A).ok()?;
            let mut seq = 0u64;

            let e1 = emit_basic(
                &log_file,
                &mut seq,
                &oid,
                (WatchPassKind::StaticVerify, ClaimStatus::Observed),
                "first ok",
                (vec![], vec![]),
            )
            .ok()?;
            let bytes_after_e1 = fs::read(&log_file).ok()?;

            let rollback_failed = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("persistent sync error"))),
                || {
                    emit_basic(
                        &log_file,
                        &mut seq,
                        &oid,
                        (WatchPassKind::DstSweep, ClaimStatus::Observed),
                        "rollback fail",
                        (vec![e1], vec![]),
                    )
                },
            );
            assert!(matches!(
                rollback_failed,
                Err(RunnerError::Io { operation: "rollback watch signal log", ref detail })
                    if detail.contains("persistent sync error") && detail.contains("rollback to ")
            ));
            assert_eq!(seq, 1);
            assert_eq!(fs::read(&log_file).ok()?, bytes_after_e1);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn serializes_stale_cursors_lock_contention_torn_tail_and_disk_overflow() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-emit-parts-locked");
            let log_file = dir.join("signals.jsonl");
            let oid = GitOid::try_new(OID_A).ok()?;
            let ok_ps = (WatchPassKind::StaticVerify, ClaimStatus::Observed);

            let mut seq = 0u64;
            let e1 =
                emit_basic(&log_file, &mut seq, &oid, ok_ps, "first ok", (vec![], vec![])).ok()?;
            assert_eq!(e1, EventId::try_new(WATCH_PRODUCER_ID, 1).ok()?);

            let mut stale_seq = 0u64;
            let e2 = emit_basic(
                &log_file,
                &mut stale_seq,
                &oid,
                ok_ps,
                "second watcher ok",
                (vec![], vec![]),
            )
            .ok()?;
            assert_eq!(e2, EventId::try_new(WATCH_PRODUCER_ID, 2).ok()?);
            assert_eq!(stale_seq, 2);

            let lf = fs::OpenOptions::new().read(true).append(true).open(&log_file).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold emit lock").ok()?;
            let mut held_seq = 2u64;
            assert!(matches!(
                emit_basic(&log_file, &mut held_seq, &oid, ok_ps, "contended", (vec![], vec![])),
                Err(RunnerError::SignalLogLocked { .. })
            ));
            assert_eq!(held_seq, 2);
            drop(held);

            let mut with_torn = fs::read(&log_file).ok()?;
            with_torn.extend_from_slice(b"{\"torn\":true");
            fs::write(&log_file, &with_torn).ok()?;
            let mut torn_seq = 2u64;
            let torn_fail = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("watch tail sync fail"))),
                || {
                    emit_basic(
                        &log_file,
                        &mut torn_seq,
                        &oid,
                        ok_ps,
                        "after torn fail",
                        (vec![], vec![]),
                    )
                },
            );
            assert!(matches!(
                torn_fail,
                Err(RunnerError::Io { operation: "truncate torn watch signal log tail", .. })
            ));
            assert_eq!(torn_seq, 2);
            fs::write(&log_file, &with_torn).ok()?;
            let e3 = emit_basic(
                &log_file,
                &mut torn_seq,
                &oid,
                ok_ps,
                "after torn ok",
                (vec![], vec![]),
            )
            .ok()?;
            assert_eq!(e3, EventId::try_new(WATCH_PRODUCER_ID, 3).ok()?);
            assert_eq!(torn_seq, 3);
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_blocked_parent_disk_overflow_and_corrupt_log() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-emit-parts-disk-err");
            let oid = GitOid::try_new(OID_A).ok()?;
            let ok_ps = (WatchPassKind::StaticVerify, ClaimStatus::Observed);

            let blocker = dir.join("blk");
            fs::write(&blocker, b"x").ok()?;
            let mut blk_seq = 0u64;
            assert!(matches!(
                emit_basic(
                    &blocker.join("watch.jsonl"),
                    &mut blk_seq,
                    &oid,
                    ok_ps,
                    "blocked parent",
                    (vec![], vec![]),
                ),
                Err(RunnerError::Io { operation: "create signal log parent directory", .. })
            ));

            let ov_file = dir.join("ov.jsonl");
            let mut max_minus_one = (i64::MAX as u64) - 1;
            let max_id =
                emit_basic(&ov_file, &mut max_minus_one, &oid, ok_ps, "max seq", (vec![], vec![]))
                    .ok()?;
            assert_eq!(*max_id.seq(), i64::MAX as u64);
            let mut fresh_seq = 0u64;
            assert!(matches!(
                emit_basic(&ov_file, &mut fresh_seq, &oid, ok_ps, "overflow", (vec![], vec![])),
                Err(RunnerError::InvalidConfig { field: "watch_event_id", .. })
            ));
            assert_eq!(fresh_seq, 0);

            let corrupt_file = dir.join("corrupt.jsonl");
            fs::write(&corrupt_file, "{bad}\n").ok()?;
            let mut corrupt_seq = 0u64;
            assert!(matches!(
                emit_basic(
                    &corrupt_file,
                    &mut corrupt_seq,
                    &oid,
                    ok_ps,
                    "corrupt",
                    (vec![], vec![]),
                ),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod reader_matches_bounded_bytes {
    use super::*;

    struct CountingReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl io::Read for CountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rem = &self.data[self.pos..];
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct ErrReader;

    impl io::Read for ErrReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "read fail"))
        }
    }

    #[test]
    fn verifies_exact_bytes_within_max_bytes_plus_one_and_rejects_errors() {
        let mut exact = CountingReader { data: b"hello", pos: 0 };
        assert!(reader_matches_bounded_bytes(&mut exact, b"hello", 5));
        assert_eq!(exact.pos, 5);

        let mut shorter = CountingReader { data: b"hel", pos: 0 };
        assert!(!reader_matches_bounded_bytes(&mut shorter, b"hello", 5));

        let mut damaged = CountingReader { data: b"hxllo", pos: 0 };
        assert!(!reader_matches_bounded_bytes(&mut damaged, b"hello", 5));

        // Exact max_bytes + 1 overlong payload must be rejected (detects trailing garbage).
        let mut overlong_one = CountingReader { data: b"hello!", pos: 0 };
        assert!(!reader_matches_bounded_bytes(&mut overlong_one, b"hello", 5));
        assert_eq!(overlong_one.pos, 6);

        // Arbitrarily large trailing payload must stop reading at max_bytes + 1.
        let huge = vec![b'x'; 64];
        let mut overlong_many = CountingReader { data: &huge, pos: 0 };
        assert!(!reader_matches_bounded_bytes(&mut overlong_many, &huge[..5], 5));
        assert_eq!(overlong_many.pos, 6);

        // Read errors fail closed as non-matching.
        let mut err_reader = ErrReader;
        assert!(!reader_matches_bounded_bytes(&mut err_reader, b"hello", 5));
    }
}

mod persist_pass_output_artifact_with_io {
    use super::*;

    #[test]
    fn enforces_bounds_preserves_colliding_temp_file_and_cleans_up_on_write_sync_or_rename_error() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-persist-artifact-io");
            let log_file = dir.join("signals.jsonl");
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(201)?);

            assert!(matches!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &temp_id,
                    b"1234",
                    3,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                ),
                Err(RunnerError::Io { operation: "persist watch pass output artifact", .. })
            ));
            assert!(matches!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &temp_id,
                    b"dig",
                    MAX_WATCH_PASS_OUTPUT_BYTES,
                    |_| Err(ArtifactDigestError::InvalidHex),
                    write_artifact_bytes_file,
                    |_| Ok(()),
                ),
                Err(RunnerError::InvalidConfig { field: "watch_artifact_digest", .. })
            ));

            let blocker = dir.join("blocker");
            fs::write(&blocker, b"x").ok()?;
            assert!(
                persist_pass_output_artifact_with_io(
                    &blocker.join("s.jsonl"),
                    &temp_id,
                    b"hi",
                    MAX_WATCH_PASS_OUTPUT_BYTES,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                )
                .is_err()
            );

            // Commit at exact max_bytes boundary + verified deduplication hit (skips write & sync).
            let d = persist_pass_output_artifact_with_io(
                &log_file,
                &temp_id,
                b"hello",
                5,
                ArtifactDigest::sha256_from_bytes,
                write_artifact_bytes_file,
                |_| Ok(()),
            )
            .ok()?;
            assert_eq!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &temp_id,
                    b"hello",
                    5,
                    ArtifactDigest::sha256_from_bytes,
                    |_, _| Err(RunnerError::Io { operation: "w", detail: "must skip".to_owned() }),
                    |_| Err(io::Error::other("must skip")),
                )
                .ok(),
                Some(d.clone())
            );
            assert_eq!(
                FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file)).get(&d),
                ArtifactLookup::Available(b"hello".to_vec())
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn replaces_damaged_overlong_symlink_and_unreadable_artifacts() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-persist-artifact-io-repair");
            let log_file = dir.join("signals.jsonl");
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(206)?);
            let d = persist_pass_output_artifact_with_io(
                &log_file,
                &temp_id,
                b"hello",
                5,
                ArtifactDigest::sha256_from_bytes,
                write_artifact_bytes_file,
                |_| Ok(()),
            )
            .ok()?;

            // Damaged (shorter), same-length corrupted, and overlong (> max_bytes) files are atomically replaced.
            let final_path = watch_artifacts_dir(&log_file).join(d.storage_file_name());
            for damaged in [&b"hel"[..], &b"hxllo"[..], &b"hello!"[..], &b"hello-extra-bytes"[..]] {
                fs::write(&final_path, damaged).ok()?;
                let repaired = persist_pass_output_artifact_with_io(
                    &log_file,
                    &temp_id,
                    b"hello",
                    5,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                )
                .ok()?;
                assert_eq!(repaired, d);
                assert_eq!(fs::read(&final_path).ok().as_deref(), Some(&b"hello"[..]));
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::{PermissionsExt as _, symlink};

                // Symlink pointing to matching bytes must NOT be trusted; atomic rename replaces it with a regular file.
                let outside = dir.join("outside-match");
                fs::write(&outside, b"hello").ok()?;
                fs::remove_file(&final_path).ok()?;
                symlink(&outside, &final_path).ok()?;
                assert!(fs::symlink_metadata(&final_path).ok()?.file_type().is_symlink());
                let from_link = persist_pass_output_artifact_with_io(
                    &log_file,
                    &temp_id,
                    b"hello",
                    5,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                )
                .ok()?;
                assert_eq!(from_link, d);
                assert!(fs::symlink_metadata(&final_path).ok()?.file_type().is_file());
                assert_eq!(fs::read(&final_path).ok().as_deref(), Some(&b"hello"[..]));
                assert_eq!(fs::read(&outside).ok().as_deref(), Some(&b"hello"[..]));

                // Unreadable regular file (0o000) fails open and is atomically replaced with verified bytes.
                fs::write(&final_path, b"bad").ok()?;
                fs::set_permissions(&final_path, fs::Permissions::from_mode(0o000)).ok()?;
                let from_unreadable = persist_pass_output_artifact_with_io(
                    &log_file,
                    &temp_id,
                    b"hello",
                    5,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                )
                .ok()?;
                assert_eq!(from_unreadable, d);
                assert_eq!(fs::read(&final_path).ok().as_deref(), Some(&b"hello"[..]));
            }

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn preserves_colliding_temp_file_and_cleans_up_owned_temp_on_failure() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-persist-artifact-io-cleanup");
            let log_file = dir.join("signals.jsonl");
            fs::create_dir_all(watch_artifacts_dir(&log_file)).ok()?;

            // Colliding pre-existing temp file must NOT be deleted on AlreadyExists error.
            let pinned = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(202)?);
            let d_col = ArtifactDigest::sha256_from_bytes(b"collide").ok()?;
            let col_tmp = watch_artifacts_dir(&log_file)
                .join(format!(".{}-202-1.tmp", d_col.storage_file_name()));
            fs::write(&col_tmp, b"keep-me").ok()?;
            assert!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &pinned,
                    b"collide",
                    MAX_WATCH_PASS_OUTPUT_BYTES,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                )
                .is_err()
            );
            assert_eq!(fs::read(&col_tmp).ok().as_deref(), Some(&b"keep-me"[..]));

            // Write failure cleans up created temp file.
            let write_fail_tmp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(203)?);
            let write_fail_digest = ArtifactDigest::sha256_from_bytes(b"wf-clean").ok()?;
            let write_fail_path = watch_artifacts_dir(&log_file)
                .join(format!(".{}-203-1.tmp", write_fail_digest.storage_file_name()));
            assert!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &write_fail_tmp,
                    b"wf-clean",
                    MAX_WATCH_PASS_OUTPUT_BYTES,
                    ArtifactDigest::sha256_from_bytes,
                    |_, _| Err(RunnerError::Io { operation: "w", detail: "w".to_owned() }),
                    |_| Ok(()),
                )
                .is_err()
            );
            assert!(!write_fail_path.exists());

            // Sync failure cleans up created temp file.
            let sync_fail_tmp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(204)?);
            let sync_fail_digest = ArtifactDigest::sha256_from_bytes(b"sf-clean").ok()?;
            let sync_fail_path = watch_artifacts_dir(&log_file)
                .join(format!(".{}-204-1.tmp", sync_fail_digest.storage_file_name()));
            assert!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &sync_fail_tmp,
                    b"sf-clean",
                    MAX_WATCH_PASS_OUTPUT_BYTES,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Err(io::Error::other("sync")),
                )
                .is_err()
            );
            assert!(!sync_fail_path.exists());

            // Rename failure cleans up created temp file.
            let ren_tmp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(205)?);
            let d_ren = ArtifactDigest::sha256_from_bytes(b"ren-clean").ok()?;
            fs::create_dir_all(watch_artifacts_dir(&log_file).join(d_ren.storage_file_name()))
                .ok()?;
            let ren_path = watch_artifacts_dir(&log_file)
                .join(format!(".{}-205-1.tmp", d_ren.storage_file_name()));
            assert!(
                persist_pass_output_artifact_with_io(
                    &log_file,
                    &ren_tmp,
                    b"ren-clean",
                    MAX_WATCH_PASS_OUTPUT_BYTES,
                    ArtifactDigest::sha256_from_bytes,
                    write_artifact_bytes_file,
                    |_| Ok(()),
                )
                .is_err()
            );
            assert!(!ren_path.exists());

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod persist_pass_output_artifact {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn persists_sha256_bytes_via_sync_all_and_enforces_size_limit() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-persist-artifact");
            let log_file = dir.join("signals.jsonl");
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(211)?);
            let syncs = Rc::new(Cell::new(0usize));
            let syncs_ref = Rc::clone(&syncs);
            let digest = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    syncs_ref.set(syncs_ref.get() + 1);
                    Ok(())
                }),
                || persist_pass_output_artifact(&log_file, &temp_id, b"pass-bytes"),
            )
            .ok()?;
            assert_eq!(syncs.get(), 1);
            // Verified matching existing artifact skips rewrite and sync.
            let syncs_ref2 = Rc::clone(&syncs);
            let same = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    syncs_ref2.set(syncs_ref2.get() + 1);
                    Ok(())
                }),
                || persist_pass_output_artifact(&log_file, &temp_id, b"pass-bytes"),
            )
            .ok()?;
            assert_eq!(same, digest);
            assert_eq!(syncs.get(), 1);
            assert_eq!(
                FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file)).get(&digest),
                ArtifactLookup::Available(b"pass-bytes".to_vec())
            );
            // Overlong (> MAX_WATCH_PASS_OUTPUT_BYTES) damaged file is atomically replaced.
            let artifact_path = watch_artifacts_dir(&log_file).join(digest.storage_file_name());
            fs::write(&artifact_path, vec![b'z'; MAX_WATCH_PASS_OUTPUT_BYTES + 16]).ok()?;
            let syncs_ref3 = Rc::clone(&syncs);
            let repaired = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    syncs_ref3.set(syncs_ref3.get() + 1);
                    Ok(())
                }),
                || persist_pass_output_artifact(&log_file, &temp_id, b"pass-bytes"),
            )
            .ok()?;
            assert_eq!(repaired, digest);
            assert_eq!(syncs.get(), 2);
            assert_eq!(
                FileArtifactStore::open_readonly(watch_artifacts_dir(&log_file)).get(&digest),
                ArtifactLookup::Available(b"pass-bytes".to_vec())
            );
            let oversized = vec![b'x'; MAX_WATCH_PASS_OUTPUT_BYTES + 1];
            assert!(persist_pass_output_artifact(&log_file, &temp_id, &oversized).is_err());
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// A signal must not name an artifact that does not have the output.
    #[test]
    fn damaged_artifact_is_not_taken_for_the_output() {
        let dir = fresh_temp_dir("damaged-artifact");
        let log = dir.join("signals.jsonl");
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let first = persist_pass_output_artifact(&log, &ids, b"pass-bytes").expect("an artifact");
        let path = watch_artifacts_dir(&log).join(first.storage_file_name());
        fs::write(&path, b"pass").expect("damage");
        let again = persist_pass_output_artifact(&log, &ids, b"pass-bytes");
        let bytes = fs::read(&path);
        drop(fs::remove_dir_all(&dir));
        assert_eq!(again.ok(), Some(first));
        assert_eq!(bytes.ok().as_deref(), Some(&b"pass-bytes"[..]));
    }
}

mod collect_pass_artifacts_with_tag {
    use super::*;

    #[test]
    fn builds_pure_pass_artifacts_across_dst_cov_mutants_and_failures() {
        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::sha256_from_bytes(b"collect-bytes").ok()?;
            let w = SeedWindow::try_new(0, SeedCount::const_new::<10>())?;
            let state = CommitExplorationState::default();

            // DstSweep passing ignores stale DST-FAILURE markers and advances window without witnesses.
            let fail_line =
                "DST-FAILURE track=power_loss seed=9 trials=2 repeats=false replay=\"cmd\" error=E";
            let ok_sweep = collect_pass_artifacts_with_tag(
                WatchPassKind::DstSweep,
                WatchPassOutcome::Passed,
                Some(w),
                "",
                fail_line,
                None,
                None,
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert_eq!(ok_sweep.persisted_window, Some(w));
            assert_eq!(ok_sweep.signals.len(), 1);
            assert_eq!(ok_sweep.signals[0].witness, None);

            // DstSweep OracleFailed with DST-FAILURE markers emits typed DstSeed signals.
            let failed_sweep = collect_pass_artifacts_with_tag(
                WatchPassKind::DstSweep,
                WatchPassOutcome::OracleFailed,
                Some(w),
                "",
                fail_line,
                None,
                Some(&digest),
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert_eq!(failed_sweep.persisted_window, Some(w));
            assert_eq!(failed_sweep.signals.len(), 1);
            assert!(matches!(
                failed_sweep.signals[0].witness,
                Some(ReproWitness::DstSeed { seed: 9, .. })
            ));

            // Invalid tag falls back to ArtifactEvidence; empty failure markers & HarnessFailed preserve detail.
            let bad_tag = collect_pass_artifacts_with_tag(
                WatchPassKind::DstSweep,
                WatchPassOutcome::OracleFailed,
                None,
                "",
                fail_line,
                None,
                Some(&digest),
                "bad-tag",
                &state,
            );
            assert!(matches!(
                bad_tag.signals[0].witness,
                Some(ReproWitness::ArtifactEvidence { .. })
            ));
            assert!(
                bad_tag.signals[0].detail.as_deref().is_some_and(|d| d.starts_with("artifact="))
            );

            let harness_fail = collect_pass_artifacts_with_tag(
                WatchPassKind::DstSweep,
                WatchPassOutcome::HarnessFailed,
                Some(w),
                "",
                "build failed",
                Some("compile error".to_owned()),
                None,
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert_eq!(harness_fail.persisted_window, None);
            assert_eq!(harness_fail.signals[0].witness, None);
            assert_eq!(harness_fail.signals[0].detail.as_deref(), Some("compile error"));

            let static_fail = collect_pass_artifacts_with_tag(
                WatchPassKind::StaticVerify,
                WatchPassOutcome::OracleFailed,
                None,
                "MISSED crates/symbiote-kernel/src/lib.rs:1:1: x",
                fail_line,
                Some("verify failed".to_owned()),
                Some(&digest),
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert!(!static_fail.surviving_mutant_detected);
            assert!(matches!(
                static_fail.signals[0].witness,
                Some(ReproWitness::ArtifactEvidence { .. })
            ));
            assert!(
                static_fail.signals[0]
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("verify failed") && d.starts_with("artifact="))
            );

            // DstSweep OracleFailed above MAX_PARSED_DST_FAILURES emits round-robin DstSeed
            // witnesses plus one explicit overflow notice while advancing the seed window.
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn builds_overflow_notice_signal_for_dst_sweeps_over_limit() {
        use core::fmt::Write as _;

        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::sha256_from_bytes(b"collect-bytes-overflow").ok()?;
            let w = SeedWindow::try_new(0, SeedCount::const_new::<10>())?;
            let state = CommitExplorationState::default();

            let mut overflow_out = String::new();
            for track in 0..9u8 {
                for seed in 0..8u64 {
                    let _ = writeln!(
                        overflow_out,
                        "DST-FAILURE track=t{track} seed={seed} trials=1 repeats=true replay=\"r\" error=E"
                    );
                }
            }
            let overflow_sweep = collect_pass_artifacts_with_tag(
                WatchPassKind::DstSweep,
                WatchPassOutcome::OracleFailed,
                Some(w),
                &overflow_out,
                "",
                None,
                Some(&digest),
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert_eq!(overflow_sweep.persisted_window, Some(w));
            assert_eq!(overflow_sweep.signals.len(), MAX_PARSED_DST_FAILURES + 1);
            let notice = overflow_sweep.signals.last()?;
            assert!(matches!(
                notice.witness,
                Some(ReproWitness::ArtifactEvidence { digest: ref d }) if d == &digest
            ));
            assert_eq!(notice.linked_tags.len(), 1);
            assert_eq!(notice.linked_tags[0].to_string(), WATCH_DST_FAILURE_TAG);
            let notice_detail = notice.detail.as_deref()?;
            assert!(notice_detail.contains("72 printed DST failures (64 recorded, 8 omitted)"));
            assert!(notice_detail.contains("omitted_tracks(8)=t1,t2,t3,t4,t5,t6,t7,t8"));
            assert!(notice_detail.contains(digest.as_str()));

            let overflow_no_digest = collect_pass_artifacts_with_tag(
                WatchPassKind::DstSweep,
                WatchPassOutcome::HarnessFailed,
                Some(w),
                &overflow_out,
                "",
                None,
                None,
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert_eq!(overflow_no_digest.persisted_window, None);
            assert_eq!(overflow_no_digest.signals.len(), MAX_PARSED_DST_FAILURES + 1);
            let notice_no_digest = overflow_no_digest.signals.last()?;
            assert_eq!(notice_no_digest.witness, None);
            assert!(
                notice_no_digest
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("72 printed DST failures"))
            );

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn builds_cov_probe_artifacts_without_mutating_state() {
        let state = CommitExplorationState::default();

        // DstCovProbe without reading, first reading, improved reading, and plateau without mutating state.
        let cov_none = collect_pass_artifacts_with_tag(
            WatchPassKind::DstCovProbe,
            WatchPassOutcome::Passed,
            None,
            "no total line",
            "",
            Some("keep".to_owned()),
            None,
            WATCH_DST_FAILURE_TAG,
            &state,
        );
        assert_eq!(cov_none.persisted_cov_reading, None);
        assert!(!cov_none.plateau_detected);
        assert_eq!(cov_none.signals[0].detail.as_deref(), Some("keep"));

        let cov1 = collect_pass_artifacts_with_tag(
            WatchPassKind::DstCovProbe,
            WatchPassOutcome::Passed,
            None,
            "TOTAL 50% (lines: 10/20)",
            "",
            None,
            None,
            WATCH_DST_FAILURE_TAG,
            &state,
        );
        assert_eq!(cov1.persisted_cov_reading, DstCovReading::try_new(10, 20));
        assert!(!cov1.plateau_detected);
        assert!(cov1.signals[0].detail.as_deref().is_some_and(|d| d.contains("coverage reading")));
        assert_eq!(state.last_cov_reading, None);

        let prev_state = CommitExplorationState {
            last_cov_reading: DstCovReading::try_new(10, 20),
            ..CommitExplorationState::default()
        };
        let cov_improved = collect_pass_artifacts_with_tag(
            WatchPassKind::DstCovProbe,
            WatchPassOutcome::Passed,
            None,
            "TOTAL 60% (lines: 12/20)",
            "",
            None,
            None,
            WATCH_DST_FAILURE_TAG,
            &prev_state,
        );
        assert!(!cov_improved.plateau_detected);
        assert!(
            cov_improved.signals[0]
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("coverage reading"))
        );

        let cov_plateau = collect_pass_artifacts_with_tag(
            WatchPassKind::DstCovProbe,
            WatchPassOutcome::Passed,
            None,
            "TOTAL 50% (lines: 10/20)",
            "",
            None,
            None,
            WATCH_DST_FAILURE_TAG,
            &prev_state,
        );
        assert!(cov_plateau.plateau_detected);
        assert!(
            cov_plateau.signals[0]
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("uncovered plateau detected"))
        );
    }

    #[test]
    fn builds_mutant_probe_artifacts_for_pass_hit_and_fallback() {
        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::sha256_from_bytes(b"collect-bytes-mut").ok()?;
            let state = CommitExplorationState::default();

            // DstMutantsProbe passing ignores stale MISSED markers, surviving mutant, and fallback.
            let mut_pass = collect_pass_artifacts_with_tag(
                WatchPassKind::DstMutantsProbe,
                WatchPassOutcome::Passed,
                None,
                "MISSED crates/symbiote-kernel/src/lib.rs:1:1: x",
                "",
                None,
                None,
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert!(!mut_pass.surviving_mutant_detected);
            assert_eq!(mut_pass.signals[0].witness, None);
            let mut_hit = collect_pass_artifacts_with_tag(
                WatchPassKind::DstMutantsProbe,
                WatchPassOutcome::OracleFailed,
                None,
                "MISSED crates/symbiote-kernel/src/lib.rs:1:1: x",
                "",
                Some("mutants".to_owned()),
                Some(&digest),
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert!(mut_hit.surviving_mutant_detected);
            assert!(matches!(
                mut_hit.signals[0].witness,
                Some(ReproWitness::SurvivingMutant { .. })
            ));

            let mut_miss = collect_pass_artifacts_with_tag(
                WatchPassKind::DstMutantsProbe,
                WatchPassOutcome::HarnessFailed,
                None,
                "build error",
                "",
                None,
                Some(&digest),
                WATCH_DST_FAILURE_TAG,
                &state,
            );
            assert!(!mut_miss.surviving_mutant_detected);
            assert!(matches!(
                mut_miss.signals[0].witness,
                Some(ReproWitness::ArtifactEvidence { .. })
            ));

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

/// What a run leaves in its signal log and on the disk when it is killed, finds much, or is not
/// alone.
mod execute_watch_with_ports {
    use core::fmt::Write as _;

    use symbiote_babl::{HumanVerdict, RationaleText};
    use symbiote_babl_runner::babl_f::{BablFDecideOptions, execute_babl_f_decide};
    use symbiote_babl_runner::watch::WatchReport;

    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    /// Run the watch once over a log with `bytes`, with one passing `verify`, or with a sweep that
    /// has `failures`, each of a track and a seed. Returns how the run ended, and what the log
    /// then has.
    fn run_over(
        label: &str,
        bytes: &str,
        failures: &[(u8, u64)],
    ) -> Option<(Result<WatchReport, RunnerError>, String)> {
        let dir = fresh_temp_dir(label);
        let log = dir.join("signals.jsonl");
        fs::write(&log, bytes).ok()?;
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let mut options = make_watch_options(
            Some(WatchScratchDir::try_new(text(dir.join("scratch"))).ok()?),
            Some(SignalLogPath::try_new(text(log.clone())).ok()?),
        )?;
        if failures.is_empty() {
            options.max_passes = WatchMaxPasses::const_new::<1>();
        }
        let clock = Arc::new(ManualClock::new());
        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        runner.push_ok(&format!("{OID_A}\n"));
        runner.push_worktree_add_ok();
        runner.push_ok("");
        runner.push_ok(&format!("{OID_A}\n"));
        let mut output = String::new();
        for (track, seed) in failures {
            let _ = writeln!(
                output,
                "DST-FAILURE track=t{track} seed={seed} trials=1 repeats=true replay=\"r\" error=E"
            );
        }
        output.push_str(
            "dst: all 9 seed-window tracks finished start_seed=0 seeds=25 trials=1 (failed: some)",
        );
        runner.push_fail(1, &output);
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let wait = ManualDrainWait::new(Arc::clone(&clock));
        let ended = execute_watch_with_ports(
            &options,
            &mut runner,
            &clock,
            &ids,
            &wait,
            &AtomicBool::new(false),
        );
        let after = fs::read_to_string(&log).ok()?;
        drop(fs::remove_dir_all(&dir));
        Some((ended, after))
    }

    /// Bound to `spec/features/babl.feature` (`@BABL-26`).
    #[test]
    fn watch_starts_again_after_a_torn_last_line() {
        let torn = &LOG[..LOG.len() - 20];
        let (ended, after) = run_over("torn-line", torn, &[]).expect("a run");
        assert!(ended.is_ok(), "the watch does not start after a torn line: {ended:?}");
        let (records, _) = parse_and_replay_signal_log(&after).expect("repaired log");
        assert_eq!(records.len(), 2);
        assert_eq!(*records[1].event_id.seq(), 2);
    }

    /// Bound to `spec/features/babl.feature` (`@BABL-26`).
    #[test]
    fn next_signal_starts_a_line_of_its_own_after_a_line_without_an_end() {
        let (ended, after) = run_over("open-line", LOG.trim_end(), &[]).expect("a run");
        assert!(ended.is_ok(), "{ended:?}");
        let (records, _) =
            parse_and_replay_signal_log(&after).expect("the next signal spoiled the log");
        // The unacknowledged trailing line without `\n` is dropped even when syntactically valid,
        // so the newly appended verify pass takes sequence 2 on its own line.
        assert_eq!(records.len(), 2);
        assert_eq!(*records[1].event_id.seq(), 2);
    }

    /// A damaged line that DOES end with `\n` must still refuse the log (`@BABL-26`).
    #[test]
    fn damaged_line_with_newline_still_refuses_watch_startup() {
        let first_line = LOG.lines().next().expect("first line");
        let damaged = format!("{first_line}\n{{damaged}}\n");
        let (ended, _) = run_over("damaged-complete-line", &damaged, &[]).expect("a run");
        assert!(matches!(ended, Err(RunnerError::InvalidConfig { field: "signal_log", .. })));
    }

    /// The log has the first of two failures of one sweep. The sweep must run again, because the
    /// second failure is nowhere.
    #[test]
    fn sweep_with_a_failure_that_is_not_in_the_log_runs_again() {
        let (ended, after) = run_over("lost-failure", "", &[(0, 3), (0, 8)]).expect("a run");
        assert_eq!(ended.map(|report| report.signals_emitted), Ok(3));
        let lines: Vec<&str> = after.lines().take(2).collect();
        let (partial_records, _) =
            parse_and_replay_signal_log(&format!("{}\n", lines.join("\n"))).expect("two signals");
        assert!(partial_records[1].seed_window.is_none());
        let partial_states = rehydrate_commit_states(&partial_records);
        let partial_next: Vec<u64> = partial_states.values().map(|state| state.next_seed).collect();
        assert_eq!(partial_next, [0], "the sweep counts as done");

        let (full_records, _) = parse_and_replay_signal_log(&after).expect("three signals");
        assert!(full_records[1].seed_window.is_none());
        assert_eq!(
            full_records[2].seed_window,
            SeedWindow::try_new(0, SeedCount::const_new::<25>())
        );
        let full_states = rehydrate_commit_states(&full_records);
        let full_next: Vec<u64> = full_states.values().map(|state| state.next_seed).collect();
        assert_eq!(full_next, [25]);
    }

    /// A failed append in the middle of a multi-failure sweep leaves the seed cursor unchanged
    /// on disk and in memory so the next run re-executes the window (re-logging the earlier
    /// flushed witness harmlessly) and persists every failure with `seed_window` on the last one.
    #[test]
    fn mid_sweep_append_failure_leaves_seed_cursor_unchanged_and_reruns_window() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("mid-sweep-append-fail");
            let scratch = dir.join("scratch");
            let log = dir.join("signals.jsonl");
            let mut options = make_watch_options(
                Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
                Some(SignalLogPath::try_new(log.to_string_lossy().into_owned()).ok()?),
            )?;
            options.exploration_mode = WatchExplorationMode::Continuous;
            options.cycle_limit = WatchCycleLimit::Once;

            let mut sweep_out = String::new();
            sweep_out.push_str(
                "DST-FAILURE track=t0 seed=3 trials=1 repeats=true replay=\"r 3\" error=E\n",
            );
            sweep_out.push_str(
                "DST-FAILURE track=t0 seed=8 trials=1 repeats=true replay=\"r 8\" error=E\n",
            );
            sweep_out.push_str(
                "dst: all 9 seed-window tracks finished start_seed=0 seeds=25 trials=1 (failed: t0)\n",
            );

            let clock = Arc::new(ManualClock::new());
            let mut runner1 = ScriptedWatchRunner::new(Arc::clone(&clock));
            runner1.push_ok(&format!("{OID_A}\n"));
            runner1.push_worktree_add_ok();
            runner1.push_ok("");
            runner1.push_ok(&format!("{OID_A}\n"));
            runner1.push_fail(1, &sweep_out);
            runner1.push_ok("");
            runner1.push_ok("");

            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let go_on = AtomicBool::new(false);

            // Sync calls: 1 = static_verify signal, 2 = artifact sync_all, 3 = failure #1 signal,
            // 4 = failure #2 signal (injected failure), 5 = rollback sync_data (succeeds).
            let sync_calls = std::cell::Cell::new(0u32);
            let failed_run = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(move |_| {
                    let n = sync_calls.get() + 1;
                    sync_calls.set(n);
                    if n == 4 {
                        Err(io::Error::other("injected mid-sweep signal sync failure"))
                    } else {
                        Ok(())
                    }
                }),
                || execute_watch_with_ports(&options, &mut runner1, &clock, &ids, &wait, &go_on),
            );
            assert!(matches!(
                failed_run,
                Err(RunnerError::Io { operation: "sync watch signal log", ref detail })
                    if detail.contains("injected mid-sweep signal sync failure")
            ));

            let (after_fail, _) = load_signal_log(&log).ok()?;
            assert_eq!(after_fail.len(), 2);
            assert!(after_fail[0].seed_window.is_none());
            assert!(after_fail[1].seed_window.is_none());
            let states_after_fail = rehydrate_commit_states(&after_fail);
            let oid = GitOid::try_new(OID_A).ok()?;
            let st_fail = states_after_fail.get(&oid)?;
            assert_eq!(st_fail.next_seed, 0);
            assert_eq!(st_fail.completed_windows, 0);

            // Restart in continuous mode: static_verify already persisted, so it re-runs the
            // uncompleted DST sweep at --start-seed 0 and commits both witnesses with seed_window
            // on the last signal.
            let mut runner2 = ScriptedWatchRunner::new(Arc::clone(&clock));
            runner2.push_ok(&format!("{OID_A}\n"));
            runner2.push_worktree_add_ok();
            runner2.push_fail(1, &sweep_out);
            runner2.push_ok("");
            runner2.push_ok("");

            let rerun =
                execute_watch_with_ports(&options, &mut runner2, &clock, &ids, &wait, &go_on)
                    .ok()?;
            assert_eq!(rerun.signals_emitted, 2);
            assert_eq!(
                rerun.passes[0].seed_window,
                SeedWindow::try_new(0, SeedCount::const_new::<25>())
            );
            let dst_call = runner2.calls.iter().find(|c| c.spec.program.as_str() == "cargo")?;
            assert!(dst_call.spec.args.as_slice().windows(2).any(|w| w == ["--start-seed", "0"]));

            let (after_rerun, _) = load_signal_log(&log).ok()?;
            assert_eq!(after_rerun.len(), 4);
            assert!(after_rerun[2].seed_window.is_none());
            assert_eq!(
                after_rerun[3].seed_window,
                SeedWindow::try_new(0, SeedCount::const_new::<25>())
            );
            let states_after_rerun = rehydrate_commit_states(&after_rerun);
            let st_rerun = states_after_rerun.get(&oid)?;
            assert_eq!(st_rerun.next_seed, 25);
            assert_eq!(st_rerun.completed_windows, 1);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// More failures than the watch takes from one sweep: nine tracks with the eight that a track
    /// prints at most (`T-BUG-WATCH-DROPS-FAILURES-OVER-LIMIT`).
    #[test]
    fn sweep_with_too_many_failures_does_not_count_as_done_in_silence() {
        let failures: Vec<(u8, u64)> =
            (0..9).flat_map(|track| (0..8).map(move |seed| (track, seed))).collect();
        let (ended, after) = run_over("many-failures", "", &failures).expect("a run");
        let report = ended.expect("a completed watch report");
        assert_eq!(
            report.signals_emitted,
            1 + u32::try_from(MAX_PARSED_DST_FAILURES).unwrap_or(0) + 1
        );
        let (records, signal_log) = parse_and_replay_signal_log(&after).expect("a log");
        assert_eq!(records.len(), 1 + MAX_PARSED_DST_FAILURES + 1);
        assert_eq!(signal_log.len(), records.len());

        // Seed window advances so commits with many failing tracks still make progress.
        let states = rehydrate_commit_states(&records);
        let next: Vec<u64> = states.values().map(|state| state.next_seed).collect();
        assert_eq!(next, [25]);

        // Round-robin fairness: every failing track t0..=t8 gets witness signals (t0 gets 8, t1..=t8 get 7).
        for track in 0..9u8 {
            let prefix = format!("track=t{track} ");
            let track_signals = records[1..=MAX_PARSED_DST_FAILURES]
                .iter()
                .filter(|rec| match rec.event.body() {
                    SignalBody::Observation(obs) => obs.summary.as_str().contains(&prefix),
                    _ => false,
                })
                .count();
            let expected = if track == 0 { 8 } else { 7 };
            assert_eq!(track_signals, expected, "unexpected witness count for track t{track}");
        }

        // The overflow notice explicitly names total printed failures, omitted count, and affected tracks.
        let overflow_record = records.last().expect("overflow notice record");
        let obs = match overflow_record.event.body() {
            SignalBody::Observation(obs) => Some(obs),
            _ => None,
        }
        .expect("expected Observation overflow notice");
        assert!(matches!(obs.witness, Some(ReproWitness::ArtifactEvidence { .. })));
        let summary = obs.summary.as_str();
        assert!(
            summary.contains("72 printed DST failures (64 recorded, 8 omitted)"),
            "missing printed/omitted count in overflow summary: {summary}"
        );
        assert!(
            summary.contains("omitted_tracks(8)=t1,t2,t3,t4,t5,t6,t7,t8"),
            "missing exact omitted track list in overflow summary: {summary}"
        );
        assert!(
            !summary.contains("omitted_tracks(8)=t0"),
            "track t0 had all 8 failures recorded and must not be listed as omitted: {summary}"
        );
    }

    /// Lets each cleanup by `git` work, whether there is something to clean up or not.
    struct TidyRunner(ScriptedWatchRunner);

    impl ProcessRunner for TidyRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if spec.args.as_slice().iter().any(|arg| arg == "--git-common-dir") {
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, ".git\n", String::new()));
            }
            if spec.args.as_slice().iter().any(|arg| arg == "remove" || arg == "prune") {
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()));
            }
            self.0.run(spec)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            env: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            self.0.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
        }
    }

    /// Runs a second watch, of another repository, while `cargo` runs for the first one.
    struct TwoWatches {
        first: TidyRunner,
        second: Option<(WatchOptions, TidyRunner)>,
        ids: ManualTempIdPort,
        clock: Arc<ManualClock>,
        /// Whether the worktree of the first one was there after the second one had run.
        is_kept: Option<bool>,
    }

    impl ProcessRunner for TwoWatches {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.first.run(spec)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            env: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if let Some((options, mut runner)) = self.second.take() {
                let wait = ManualDrainWait::new(Arc::clone(&self.clock));
                let go_on = AtomicBool::new(false);
                let ended = execute_watch_with_ports(
                    &options,
                    &mut runner,
                    &self.clock,
                    &self.ids,
                    &wait,
                    &go_on,
                );
                assert!(ended.is_ok(), "{ended:?}");
                let worktree = spec.working_dir.as_ref().map(|dir| Path::new(dir.as_str()));
                self.is_kept = worktree.map(Path::is_dir);
            }
            self.first.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
        }
    }

    /// Without `--scratch-dir`, each repository gets its own default scratch directory under the
    /// common Git directory digest, so a watch of another repository never removes an active worktree.
    #[test]
    fn watch_leaves_the_worktree_of_a_watch_of_another_repository_alone() {
        let dir = fresh_temp_dir("two-watches");
        let clock = Arc::new(ManualClock::new());
        let options = |name: &str| {
            let log = dir.join(name).to_string_lossy().into_owned();
            let mut options = make_watch_options(None, SignalLogPath::try_new(log).ok())?;
            options.repo_path = WatchRepoPath::try_new(format!("/repositories/{name}")).ok()?;
            options.max_passes = WatchMaxPasses::const_new::<1>();
            Some(options)
        };
        let runner = |oid: &str| {
            let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
            runner.push_ok(&format!("{oid}\n"));
            runner.push_worktree_add_ok();
            TidyRunner(runner)
        };
        let mut both = TwoWatches {
            first: runner(OID_A),
            second: options("second").map(|options| (options, runner(OID_B))),
            ids: ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN.saturating_add(1)),
            clock: Arc::clone(&clock),
            is_kept: None,
        };
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let wait = ManualDrainWait::new(Arc::clone(&clock));
        let options = options("first").expect("options");
        let go_on = AtomicBool::new(false);
        let ended = execute_watch_with_ports(&options, &mut both, &clock, &ids, &wait, &go_on);
        drop(fs::remove_dir_all(&dir));
        assert!(ended.is_ok(), "{ended:?}");
        assert_eq!(both.is_kept, Some(true), "the worktree of a running watch was removed");
    }

    /// Makes and looks for a worktree where `git` and the system do.
    struct PlacedRunner {
        inner: TidyRunner,
        repo: PathBuf,
        /// Whether the directory in which each `cargo` starts was there.
        is_there: Vec<bool>,
    }

    impl ProcessRunner for PlacedRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let ["-C", _, "worktree", "add", "--detach", path, _] = spec
                .args
                .as_slice()
                .iter()
                .map(symbiote_adapter_cli::CommandArg::as_str)
                .collect::<Vec<_>>()[..]
            {
                // `git -C` takes a relative path from the repository.
                let made = fs::create_dir_all(self.repo.join(path));
                assert!(made.is_ok(), "{made:?}");
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()));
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
            let dir = spec.working_dir.as_ref().map(|dir| Path::new(dir.as_str()));
            self.is_there.push(dir.is_some_and(Path::is_dir));
            self.inner.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
        }
    }

    /// `sym watch --repo <elsewhere> --scratch-dir <relative>`.
    #[test]
    fn relative_scratch_directory_is_the_same_one_for_git_and_for_the_commands() {
        let dir = fresh_temp_dir("relative-scratch");
        // Below `target`, because the watch makes it relative to the crate that is tested.
        let scratch = format!("target/watch-relative-{}", std::process::id());
        let expected_abs =
            std::path::absolute(Path::new(&scratch)).expect("absolutize relative scratch");
        let log = dir.join("signals.jsonl").to_string_lossy().into_owned();
        let clock = Arc::new(ManualClock::new());
        let mut options = make_watch_options(
            WatchScratchDir::try_new(scratch.clone()).ok(),
            SignalLogPath::try_new(log).ok(),
        )
        .expect("options");
        options.repo_path =
            WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).expect("a repository");
        options.max_passes = WatchMaxPasses::const_new::<1>();
        let mut steps = ScriptedWatchRunner::new(Arc::clone(&clock));
        steps.push_ok(&format!("{OID_A}\n"));
        let mut runner =
            PlacedRunner { inner: TidyRunner(steps), repo: dir.clone(), is_there: Vec::new() };
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let wait = ManualDrainWait::new(Arc::clone(&clock));
        let go_on = AtomicBool::new(false);
        let ended = execute_watch_with_ports(&options, &mut runner, &clock, &ids, &wait, &go_on);
        drop(fs::remove_dir_all(&dir));
        drop(fs::remove_dir_all(&scratch));
        let report = ended.expect("relative scratch dir must resolve cleanly");
        assert_eq!(Path::new(report.scratch_dir.as_str()), expected_abs.as_path());
        assert_eq!(runner.is_there, [true], "the command starts in a directory that is not there");
    }

    struct InspectingPlacedRunner {
        inner: TidyRunner,
        repo: PathBuf,
        added_worktrees: Vec<String>,
        removed_worktrees: Vec<String>,
        cargo_working_dirs: Vec<(String, bool)>,
        cargo_target_dirs: Vec<(String, bool)>,
    }

    impl ProcessRunner for InspectingPlacedRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            let args: Vec<&str> =
                spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
            match args.as_slice() {
                ["-C", _, "worktree", "add", "--detach", path, _] => {
                    self.added_worktrees.push((*path).to_owned());
                    let made = fs::create_dir_all(self.repo.join(path));
                    assert!(made.is_ok(), "{made:?}");
                    return Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        String::new(),
                        String::new(),
                    ));
                }
                ["-C", _, "worktree", "remove", "--force", path] => {
                    self.removed_worktrees.push((*path).to_owned());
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
                let exists = Path::new(&s).is_dir();
                self.cargo_working_dirs.push((s, exists));
            }
            if let SharedBuildCacheMode::SharedTargetDir(target) = env.build_cache() {
                let s = target.as_str().to_owned();
                let exists = Path::new(&s).is_dir();
                self.cargo_target_dirs.push((s, exists));
            }
            self.inner.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
        }
    }

    #[test]
    fn relative_scratch_dir_with_external_repo_unifies_git_target_working_dir_and_cleanup() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("relative-scratch-full");
            let rel_scratch = format!("target/watch-relative-full-{}", std::process::id());
            let abs_scratch = std::path::absolute(Path::new(&rel_scratch)).ok()?;
            drop(fs::remove_dir_all(&abs_scratch));

            let stale_wt = abs_scratch.join(format!("{WATCH_WORKTREE_PREFIX}stale-0"));
            let stale_target = abs_scratch.join(format!("{WATCH_TARGET_PREFIX}stale-0"));
            fs::create_dir_all(&stale_wt).ok()?;
            fs::create_dir_all(&stale_target).ok()?;

            let log = dir.join("signals.jsonl").to_string_lossy().into_owned();
            let clock = Arc::new(ManualClock::new());
            let mut options = make_watch_options(
                WatchScratchDir::try_new(rel_scratch.clone()).ok(),
                SignalLogPath::try_new(log).ok(),
            )?;
            options.repo_path = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            options.max_passes = WatchMaxPasses::const_new::<1>();

            let mut steps = ScriptedWatchRunner::new(Arc::clone(&clock));
            steps.push_ok(&format!("{OID_A}\n"));
            let mut runner = InspectingPlacedRunner {
                inner: TidyRunner(steps),
                repo: dir.clone(),
                added_worktrees: Vec::new(),
                removed_worktrees: Vec::new(),
                cargo_working_dirs: Vec::new(),
                cargo_target_dirs: Vec::new(),
            };
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let go_on = AtomicBool::new(false);
            let ended =
                execute_watch_with_ports(&options, &mut runner, &clock, &ids, &wait, &go_on);

            let report = ended.ok()?;
            assert_eq!(Path::new(report.scratch_dir.as_str()), abs_scratch.as_path());
            assert_eq!(report.cleaned_worktrees, 2);
            assert!(!stale_wt.exists());
            assert!(!stale_target.exists());

            assert_eq!(runner.added_worktrees.len(), 1);
            let pinned_wt = &runner.added_worktrees[0];
            assert!(Path::new(pinned_wt).is_absolute());
            assert!(Path::new(pinned_wt).starts_with(&abs_scratch));
            assert!(!Path::new(pinned_wt).exists());

            assert_eq!(runner.cargo_working_dirs, vec![(pinned_wt.clone(), true)]);
            assert_eq!(runner.cargo_target_dirs.len(), 1);
            let (target_dir, target_existed) = &runner.cargo_target_dirs[0];
            assert!(*target_existed);
            assert!(Path::new(target_dir).is_absolute());
            assert!(Path::new(target_dir).starts_with(&abs_scratch));
            assert!(!Path::new(target_dir).exists());

            assert_eq!(
                runner.removed_worktrees,
                vec![stale_wt.to_string_lossy().into_owned(), pinned_wt.clone()]
            );

            // Relative scratch dir whose absolutized path exceeds 4096 bytes fails closed.
            let mut oversized_opts = options;
            oversized_opts.scratch_dir = WatchScratchDir::try_new("a".repeat(4096)).ok();
            let mut err_runner = ScriptedWatchRunner::new(Arc::clone(&clock));
            assert!(matches!(
                execute_watch_with_ports(
                    &oversized_opts,
                    &mut err_runner,
                    &clock,
                    &ids,
                    &wait,
                    &go_on
                ),
                Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
            ));

            drop(fs::remove_dir_all(&dir));
            drop(fs::remove_dir_all(&abs_scratch));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// `sym babl-f decide` and `sym babl-f propose` write into the log of `sym watch`.
    ///
    /// Bound to `spec/features/babl.feature` (`@BABL-27`).
    #[test]
    fn watch_starts_again_after_a_ruling_on_one_of_its_signals() {
        let dir = fresh_temp_dir("ruling");
        let path = dir.join("signals.jsonl");
        fs::write(&path, LOG).expect("a log");
        let (records, _) = parse_and_replay_signal_log(LOG).expect("signals");
        let mut runner = ScriptedWatchRunner::new(Arc::new(ManualClock::new()));
        let ruled = execute_babl_f_decide(
            &BablFDecideOptions {
                repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).expect("a path"),
                signal_log: SignalLogPath::try_new(path.to_string_lossy().into_owned()).ok(),
                target_event: records[0].event_id,
                verdict: HumanVerdict::Rejected,
                rationale: RationaleText::try_new("does not fail any more".to_owned())
                    .expect("a text"),
                preferences: None,
                commit_oid: None,
                supersedes_rule: None,
                trade_off: None,
                retirement_gate: None,
                format: OutputFormat::Json,
            },
            &mut runner,
        );
        let log = fs::read_to_string(&path);
        drop(fs::remove_dir_all(&dir));
        assert!(ruled.is_ok(), "{ruled:?}");
        let (ended, after) = run_over("after-ruling", &log.expect("a log"), &[]).expect("a run");
        assert!(ended.is_ok(), "the watch does not start after a ruling: {ended:?}");
        let (watch_recs, causal_log) = parse_and_replay_signal_log(&after).expect("replayed");
        assert_eq!(watch_recs.len(), records.len() + 1);
        assert_eq!(causal_log.len(), records.len() + 2);
    }

    /// Runs a second watch against the same scratch directory while `cargo` runs for the first one.
    struct ContendingWatches {
        first: TidyRunner,
        second: Option<(WatchOptions, TidyRunner)>,
        ids: ManualTempIdPort,
        clock: Arc<ManualClock>,
        second_result: Option<Result<WatchReport, RunnerError>>,
        worktree_kept: Option<bool>,
    }

    impl ProcessRunner for ContendingWatches {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.first.run(spec)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            env: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if let Some((options, mut runner)) = self.second.take() {
                let wait = ManualDrainWait::new(Arc::clone(&self.clock));
                let go_on = AtomicBool::new(false);
                self.second_result = Some(execute_watch_with_ports(
                    &options,
                    &mut runner,
                    &self.clock,
                    &self.ids,
                    &wait,
                    &go_on,
                ));
                let worktree = spec.working_dir.as_ref().map(|dir| Path::new(dir.as_str()));
                self.worktree_kept = worktree.map(Path::is_dir);
            }
            self.first.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
        }
    }

    #[test]
    fn concurrent_watch_targeting_same_scratch_dir_fails_closed_before_cleanup() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("same-scratch-lock");
            let scratch = dir.join("shared-scratch");
            let log_a = dir.join("a.jsonl");
            let log_b = dir.join("b.jsonl");
            let clock = Arc::new(ManualClock::new());
            let mut opts_a = make_watch_options(
                Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
                Some(SignalLogPath::try_new(log_a.to_string_lossy().into_owned()).ok()?),
            )?;
            opts_a.max_passes = WatchMaxPasses::const_new::<1>();
            let mut opts_b = make_watch_options(
                Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
                Some(SignalLogPath::try_new(log_b.to_string_lossy().into_owned()).ok()?),
            )?;
            opts_b.max_passes = WatchMaxPasses::const_new::<1>();

            let make_runner = |oid: &str| {
                let mut r = ScriptedWatchRunner::new(Arc::clone(&clock));
                r.push_ok(&format!("{oid}\n"));
                r.push_worktree_add_ok();
                TidyRunner(r)
            };
            let mut contending = ContendingWatches {
                first: make_runner(OID_A),
                second: Some((opts_b.clone(), make_runner(OID_B))),
                ids: ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN.saturating_add(1)),
                clock: Arc::clone(&clock),
                second_result: None,
                worktree_kept: None,
            };
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let go_on = AtomicBool::new(false);
            let first_res =
                execute_watch_with_ports(&opts_a, &mut contending, &clock, &ids, &wait, &go_on);
            assert!(first_res.is_ok(), "{first_res:?}");
            assert_eq!(contending.worktree_kept, Some(true));
            let second_err = contending.second_result?.err()?;
            assert!(
                matches!(second_err, RunnerError::ScratchDirLocked { .. }),
                "expected ScratchDirLocked, got {second_err:?}"
            );
            assert!(second_err.to_string().contains("already locked"));

            // After the first watcher exited and released its lock, a stale leftover is cleaned up.
            let stale_wt = scratch.join(format!("{WATCH_WORKTREE_PREFIX}crashed-1"));
            let stale_target = scratch.join(format!("{WATCH_TARGET_PREFIX}crashed-1"));
            fs::create_dir_all(&stale_wt).ok()?;
            fs::create_dir_all(&stale_target).ok()?;
            let mut after_runner = make_runner(OID_B);
            let after_res =
                execute_watch_with_ports(&opts_b, &mut after_runner, &clock, &ids, &wait, &go_on)
                    .ok()?;
            assert!(!stale_wt.exists());
            assert!(!stale_target.exists());
            assert_eq!(after_res.cleaned_worktrees, 2);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod parse_and_replay_signal_log {
    use symbiote_babl::{HumanRulingPayload, HumanVerdict, RationaleText, SignalEvent};
    use symbiote_babl_runner::babl_f::{
        BABLF_BACKTEST_PRODUCER_ID, BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID,
        BABLF_HUMAN_RULING_PRODUCER_ID,
    };
    use symbiote_runtime::encode_babl_signal_record;

    use super::*;

    #[test]
    fn replays_mixed_watch_babl_and_review_lines_and_fails_closed() {
        let checked = (|| -> Option<()> {
            let v1_watch =
                include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");
            let (v1_recs, mut causal) = parse_and_replay_signal_log(v1_watch).ok()?;
            assert_eq!(v1_recs.len(), 2);

            let ruling_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Rejected,
                commit_oid: GitOid::try_new(OID_A).ok()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![v1_recs[0].event_id]).ok()?,
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: v1_recs[0].event_id,
                    verdict: HumanVerdict::Rejected,
                    rationale: RationaleText::try_new("stale signal".to_owned()).ok()?,
                    trade_off: None,
                    rule_transitions: None,
                }),
            })
            .ok()?;
            let ruling_acc = causal
                .admit(EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 1).ok()?, ruling_ev)
                .ok()?;
            let ruling_line = encode_babl_signal_record(&ruling_acc);

            let backtest_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: GitOid::try_new(OID_B).ok()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new("backtest note".to_owned()).ok()?,
                    target_layer: Some(PreventionLayer::DeterministicTool),
                    witness: None,
                }),
            })
            .ok()?;
            let backtest_acc = causal
                .admit(EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, 1).ok()?, backtest_ev)
                .ok()?;
            let backtest_line = encode_babl_signal_record(&backtest_acc);

            let bare_review = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L3,
                status: ClaimStatus::Observed,
                commit_oid: GitOid::try_new(OID_B).ok()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new("review finding".to_owned()).ok()?,
                    target_layer: Some(PreventionLayer::Guidance),
                    witness: None,
                }),
            })
            .ok()?;
            let bare_review_line = serde_json::to_string(&bare_review).ok()?;

            let mixed =
                format!("\n{v1_watch}\n{ruling_line}\n{backtest_line}\n{bare_review_line}\n");
            let (watch_records, log) = parse_and_replay_signal_log(&mixed).ok()?;
            assert_eq!(watch_records.len(), 2);
            assert_eq!(log.len(), 5);
            assert_eq!(log.effective_status(v1_recs[0].event_id), Some(ClaimStatus::Rejected));
            let imported_id = EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 1).ok()?;
            assert!(log.get(imported_id).is_some());

            // Commit state is built strictly from watch records, not rulings/backtests/reviews.
            let states = rehydrate_commit_states(&watch_records);
            assert!(!states.contains_key(&GitOid::try_new(OID_B).ok()?));

            // Mismatched recorded depth fails closed.
            let bad_depth = ruling_line.replacen("\"depth\":1", "\"depth\":9", 1);
            assert_ne!(bad_depth, ruling_line);
            assert!(parse_and_replay_signal_log(&format!("{v1_watch}\n{bad_depth}\n")).is_err());

            // Unknown fields and malformed lines fail closed.
            assert!(
                parse_and_replay_signal_log(&format!("{v1_watch}\n{{\"extra\":1}}\n")).is_err()
            );
            assert!(parse_and_replay_signal_log("not-json").is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod seed_window_for_pass_signal {
    use super::*;

    #[test]
    fn attaches_seed_window_strictly_to_final_signal() {
        let checked = (|| -> Option<()> {
            let window = SeedWindow::try_new(10, SeedCount::const_new::<25>())?;

            // Empty batch never persists a window and never underflows.
            assert_eq!(seed_window_for_pass_signal(0, 0, Some(window)), None);
            assert_eq!(seed_window_for_pass_signal(1, 0, Some(window)), None);

            // Single-signal batch attaches window at index 0 (and preserves None).
            assert_eq!(seed_window_for_pass_signal(0, 1, Some(window)), Some(window));
            assert_eq!(seed_window_for_pass_signal(0, 1, None), None);
            assert_eq!(seed_window_for_pass_signal(1, 1, Some(window)), None);

            // Multi-signal batches omit window on every strict prefix and attach only on final index.
            assert_eq!(seed_window_for_pass_signal(0, 2, Some(window)), None);
            assert_eq!(seed_window_for_pass_signal(1, 2, Some(window)), Some(window));
            assert_eq!(seed_window_for_pass_signal(2, 2, Some(window)), None);

            assert_eq!(seed_window_for_pass_signal(0, 3, Some(window)), None);
            assert_eq!(seed_window_for_pass_signal(1, 3, Some(window)), None);
            assert_eq!(seed_window_for_pass_signal(2, 3, Some(window)), Some(window));
            assert_eq!(seed_window_for_pass_signal(2, 3, None), None);
            assert_eq!(seed_window_for_pass_signal(3, 3, Some(window)), None);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod common_git_dir {
    use super::*;

    mod scratch_dir_key {
        use super::*;

        #[test]
        fn returns_distinct_64_hex_keys_and_canonicalizes_existing_paths() {
            let checked = (|| -> Option<()> {
                let dir = fresh_temp_dir("common-git-key");
                let alpha_git = dir.join("repo-a").join(".git");
                let beta_git = dir.join("repo-b").join(".git");
                fs::create_dir_all(&alpha_git).ok()?;
                fs::create_dir_all(&beta_git).ok()?;

                let direct_a =
                    CommonGitDir::try_new(alpha_git.to_string_lossy().into_owned()).ok()?;
                let via_dotdot_a = CommonGitDir::try_new(
                    dir.join("repo-a")
                        .join("sub")
                        .join("..")
                        .join(".git")
                        .to_string_lossy()
                        .into_owned(),
                )
                .ok()?;
                fs::create_dir_all(dir.join("repo-a").join("sub")).ok()?;
                let direct_b =
                    CommonGitDir::try_new(beta_git.to_string_lossy().into_owned()).ok()?;

                let key_a = scratch_dir_key(&direct_a);
                let key_a_dotdot = scratch_dir_key(&via_dotdot_a);
                let key_b = scratch_dir_key(&direct_b);

                assert_eq!(key_a.len(), 64);
                assert!(key_a.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
                assert_eq!(key_a, key_a_dotdot);
                assert_ne!(key_a, key_b);

                // Non-existent mock paths fall back deterministically without failing.
                let mock_1 = CommonGitDir::try_new("/nonexistent/repo-one/.git".to_owned()).ok()?;
                let mock_2 = CommonGitDir::try_new("/nonexistent/repo-two/.git".to_owned()).ok()?;
                assert_eq!(scratch_dir_key(&mock_1).len(), 64);
                assert_ne!(scratch_dir_key(&mock_1), scratch_dir_key(&mock_2));

                drop(fs::remove_dir_all(&dir));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod default_scratch_dir_under {
        use super::*;

        #[test]
        fn joins_root_and_key_and_rejects_invalid_temp_roots() {
            let checked = (|| -> Option<()> {
                let common = CommonGitDir::try_new("/mock/repo-alpha/.git".to_owned()).ok()?;
                let key = scratch_dir_key(&common);
                let derived =
                    default_scratch_dir_under(&common, Path::new("/tmp"), "symbiote-backtest")
                        .ok()?;
                assert_eq!(derived.as_str(), format!("/tmp/symbiote-backtest/{key}"));
                assert!(default_scratch_dir_under(&common, Path::new("bad\nroot"), "sub").is_err());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod default_watch_scratch_dir {
        use super::*;

        #[test]
        fn uses_watch_scratch_root_and_rejects_invalid_temp_roots() {
            let checked = (|| -> Option<()> {
                let common = CommonGitDir::try_new("/mock/repo-beta/.git".to_owned()).ok()?;
                let key = scratch_dir_key(&common);
                let derived = default_watch_scratch_dir(&common, Path::new("/tmp")).ok()?;
                assert_eq!(derived.as_str(), format!("/tmp/{WATCH_SCRATCH_ROOT_DIR_NAME}/{key}"));
                assert!(default_watch_scratch_dir(&common, Path::new("bad\nroot")).is_err());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod locked_watch_scratch_dir {
    use super::*;

    mod acquire {
        use super::*;

        #[test]
        fn acquires_exclusively_rejects_contention_and_handles_fs_errors() {
            let checked = (|| -> Option<()> {
                let dir = fresh_temp_dir("locked-scratch-acquire");
                let scratch_path = dir.join("scratch");
                let scratch =
                    WatchScratchDir::try_new(scratch_path.to_string_lossy().into_owned()).ok()?;

                let first = LockedWatchScratchDir::acquire(scratch.clone()).ok()?;
                assert_eq!(first.path(), scratch_path.as_path());
                assert!(scratch_path.join(WATCH_SCRATCH_LOCK_FILE_NAME).is_file());

                let second_err = LockedWatchScratchDir::acquire(scratch.clone()).err()?;
                assert!(
                    matches!(second_err, RunnerError::ScratchDirLocked { ref scratch_dir, .. } if scratch_dir == scratch.as_str())
                );
                assert!(second_err.to_string().contains(scratch.as_str()));

                // Dropping the first lock allows a subsequent acquire.
                drop(first);
                let third = LockedWatchScratchDir::acquire(scratch).ok()?;
                drop(third);

                // Regular file blocking scratch directory creation fails with Io.
                let blocker = dir.join("file-blocker");
                fs::write(&blocker, "x").ok()?;
                let blocked_scratch =
                    WatchScratchDir::try_new(blocker.to_string_lossy().into_owned()).ok()?;
                assert!(matches!(
                    LockedWatchScratchDir::acquire(blocked_scratch),
                    Err(RunnerError::Io { operation: "create watch scratch directory", .. })
                ));

                // Directory occupying the lock file path fails with Io.
                let bad_lock_dir = dir.join("bad-lock");
                fs::create_dir_all(bad_lock_dir.join(WATCH_SCRATCH_LOCK_FILE_NAME)).ok()?;
                let bad_lock_scratch =
                    WatchScratchDir::try_new(bad_lock_dir.to_string_lossy().into_owned()).ok()?;
                assert!(matches!(
                    LockedWatchScratchDir::acquire(bad_lock_scratch),
                    Err(RunnerError::Io { operation: "open watch scratch lock", .. })
                ));

                drop(fs::remove_dir_all(&dir));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod path {
        use super::*;

        #[test]
        fn returns_locked_directory_path() {
            let checked = (|| -> Option<()> {
                let dir = fresh_temp_dir("locked-scratch-path");
                let scratch_path = dir.join("s");
                let scratch =
                    WatchScratchDir::try_new(scratch_path.to_string_lossy().into_owned()).ok()?;
                let locked = LockedWatchScratchDir::acquire(scratch).ok()?;
                assert_eq!(locked.path(), scratch_path.as_path());
                drop(locked);
                drop(fs::remove_dir_all(&dir));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod cleanup_stale_worktrees {
        use super::*;

        #[test]
        fn removes_only_watch_prefixes_and_reports_read_dir_error() {
            let checked = (|| -> Option<()> {
                let dir = fresh_temp_dir("locked-scratch-cleanup");
                let scratch_path = dir.join("s");
                let scratch =
                    WatchScratchDir::try_new(scratch_path.to_string_lossy().into_owned()).ok()?;
                let locked = LockedWatchScratchDir::acquire(scratch).ok()?;

                let stale_wt = scratch_path.join(format!("{WATCH_WORKTREE_PREFIX}1"));
                let stale_tgt = scratch_path.join(format!("{WATCH_TARGET_PREFIX}1"));
                let unrelated = scratch_path.join("keep-me");
                fs::create_dir_all(&stale_wt).ok()?;
                fs::create_dir_all(&stale_tgt).ok()?;
                fs::create_dir_all(&unrelated).ok()?;

                let clock = Arc::new(ManualClock::new());
                let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
                runner.push_ok("");
                runner.push_ok("");
                let repo = WatchRepoPath::try_new(".".to_owned()).ok()?;
                let cleaned = locked.cleanup_stale_worktrees(
                    &mut runner,
                    &repo,
                    CliTimeoutSecs::const_new::<5>(),
                );
                assert_eq!(cleaned, 1);
                assert!(!stale_wt.exists());
                assert!(!stale_tgt.exists());
                assert!(unrelated.is_dir());
                assert!(scratch_path.join(WATCH_SCRATCH_LOCK_FILE_NAME).is_file());

                // Second call with no stale worktrees cleans 0 and skips git worktree prune.
                let calls_before = runner.calls.len();
                let cleaned_zero = locked.cleanup_stale_worktrees(
                    &mut runner,
                    &repo,
                    CliTimeoutSecs::const_new::<5>(),
                );
                assert_eq!(cleaned_zero, 0);
                assert_eq!(runner.calls.len(), calls_before);

                // Removing the directory while the fd is held exercises the missing-dir fallback.
                fs::remove_dir_all(&scratch_path).ok()?;
                assert_eq!(
                    locked.cleanup_stale_worktrees(
                        &mut runner,
                        &repo,
                        CliTimeoutSecs::const_new::<5>(),
                    ),
                    0
                );

                drop(locked);
                drop(fs::remove_dir_all(&dir));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod into_scratch_dir {
        use super::*;

        #[test]
        fn returns_inner_dir_and_releases_lock() {
            let checked = (|| -> Option<()> {
                let dir = fresh_temp_dir("locked-scratch-into");
                let scratch_path = dir.join("s");
                let scratch =
                    WatchScratchDir::try_new(scratch_path.to_string_lossy().into_owned()).ok()?;
                let locked = LockedWatchScratchDir::acquire(scratch.clone()).ok()?;
                let returned = locked.into_scratch_dir();
                assert_eq!(returned, scratch);

                // Lock was released on into_scratch_dir so re-acquiring succeeds immediately.
                let reacquired = LockedWatchScratchDir::acquire(returned).ok()?;
                drop(reacquired);
                drop(fs::remove_dir_all(&dir));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod execute_watch_dyn_with_cargo {
    use super::*;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    #[test]
    fn fails_closed_on_invalid_setup_and_damaged_logs() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-exec-watch-dyn-err");
            let scratch = dir.join("scratch");
            let log = dir.join("signals.jsonl");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);

            let mut opts = make_watch_options(
                Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
                Some(SignalLogPath::try_new(log.to_string_lossy().into_owned()).ok()?),
            )?;
            opts.max_passes = WatchMaxPasses::const_new::<1>();

            // Invalid cargo_bin fails closed.
            let mut r_bad = ScriptedWatchRunner::new(Arc::clone(&clock));
            assert!(matches!(
                execute_watch_dyn_with_cargo(
                    &opts, &mut r_bad, &clock, &temp_id, &drain, &interrupt, ""
                ),
                Err(RunnerError::InvalidConfig { field: "watch_command", .. })
            ));

            // Invalid default scratch dir via oversized temp_id path fails closed.
            let mut opts_no_scratch = opts.clone();
            opts_no_scratch.scratch_dir = None;
            let huge_temp = ManualTempIdPort::new(PathBuf::from("x".repeat(4100)), NonZeroU32::MIN);
            r_bad.push_ok(".git\n");
            assert!(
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

            // Failed default signal log discovery fails closed.
            let mut opts_no_log = opts.clone();
            opts_no_log.signal_log_path = None;
            let mut r_no_git = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_no_git.push_fail(128, "not a repo");
            assert!(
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

            // Damaged committed line fails closed before running any passes.
            fs::write(&log, "{bad}\n").ok()?;
            assert!(
                execute_watch_dyn_with_cargo(
                    &opts, &mut r_bad, &clock, &temp_id, &drain, &interrupt, "cargo"
                )
                .is_err()
            );

            // Non-directory scratch file causes startup cleanup error.
            let bad_scratch = dir.join("scratch-file");
            fs::write(&bad_scratch, b"x").ok()?;
            let mut opts_bad_scratch = opts;
            opts_bad_scratch.scratch_dir =
                Some(WatchScratchDir::try_new(bad_scratch.to_string_lossy().into_owned()).ok()?);
            fs::write(&log, LOG).ok()?;
            assert!(
                execute_watch_dyn_with_cargo(
                    &opts_bad_scratch,
                    &mut r_bad,
                    &clock,
                    &temp_id,
                    &drain,
                    &interrupt,
                    "cargo",
                )
                .is_err()
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn repairs_torn_log_continues_seq_and_cleans_build_cache_on_error() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-exec-watch-dyn-ok");
            let scratch = dir.join("scratch");
            let log = dir.join("signals.jsonl");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);

            let mut opts = make_watch_options(
                Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
                Some(SignalLogPath::try_new(log.to_string_lossy().into_owned()).ok()?),
            )?;
            opts.max_passes = WatchMaxPasses::const_new::<1>();

            // Torn log with foreign producer (seq=5) + watch producer (seq=1): truncates torn tail
            // and continues strictly from watch producer seq=2 (not foreign seq=6).
            let first_line = LOG.lines().next()?;
            let foreign = first_line.replacen("\"producer\":7", "\"producer\":1", 1).replacen(
                "\"seq\":1",
                "\"seq\":5",
                1,
            );
            fs::write(&log, format!("{foreign}\n{first_line}\n{{\"torn\"")).ok()?;
            let mut r_ok = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_ok.push_ok(&format!("{OID_A}\n"));
            r_ok.push_worktree_add_ok();
            r_ok.push_ok("verify ok");
            r_ok.push_ok("");
            r_ok.push_ok("");
            let report = execute_watch_dyn_with_cargo(
                &opts, &mut r_ok, &clock, &temp_id, &drain, &interrupt, "cargo",
            )
            .ok()?;
            assert_eq!(report.stop_reason, WatchStopReason::CompletedOnce);
            assert_eq!(report.signals_emitted, 1);
            assert_eq!(report.passes[0].event_id.map(|id| *id.seq()), Some(2));

            // Loop error propagates cleanly after clearing build cache.
            let mut r_err = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_err.push_fail(128, "rev-parse failed");
            assert!(
                execute_watch_dyn_with_cargo(
                    &opts, &mut r_err, &clock, &temp_id, &drain, &interrupt, "cargo",
                )
                .is_err()
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_path_resolution_locking_seq_hydration_and_cleanup() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("exec-dyn-cargo");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);

            // 1. Invalid cargo_bin fails closed.
            let base_opts = make_watch_options(None, None)?;
            let mut r = ScriptedWatchRunner::new(Arc::clone(&clock));
            assert!(matches!(
                execute_watch_dyn_with_cargo(
                    &base_opts, &mut r, &clock, &temp_id, &drain, &interrupt, ""
                ),
                Err(RunnerError::InvalidConfig { field: "watch_command", .. })
            ));

            // 2. (None, None): resolves common git dir once, rejects bad common dir, bad temp_dir, oversized common dir.
            r.push_ok("  \n");
            assert!(
                execute_watch_dyn_with_cargo(
                    &base_opts, &mut r, &clock, &temp_id, &drain, &interrupt, "cargo"
                )
                .is_err()
            );
            let bad_temp = ManualTempIdPort::new(PathBuf::from("bad\ntemp"), NonZeroU32::MIN);
            r.push_ok(".git\n");
            assert!(
                execute_watch_dyn_with_cargo(
                    &base_opts, &mut r, &clock, &bad_temp, &drain, &interrupt, "cargo"
                )
                .is_err()
            );
            let mut long_repo_opts = base_opts.clone();
            long_repo_opts.repo_path = WatchRepoPath::try_new("r".repeat(4080)).ok()?;
            r.push_ok("g".repeat(12).as_str());
            assert!(
                execute_watch_dyn_with_cargo(
                    &long_repo_opts,
                    &mut r,
                    &clock,
                    &temp_id,
                    &drain,
                    &interrupt,
                    "cargo"
                )
                .is_err()
            );

            // 3. (None, None) happy path: resolves default scratch dir under common git digest and default signal log.
            let common_git = dir.join("repo-common-git");
            fs::create_dir_all(&common_git).ok()?;
            let mut opts_both_none = make_watch_options(None, None)?;
            opts_both_none.max_passes = WatchMaxPasses::const_new::<1>();
            let mut r_both = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_both.push_ok(&format!("{}\n", common_git.to_string_lossy()));
            r_both.push_ok(&format!("{OID_A}\n"));
            r_both.push_worktree_add_ok();
            r_both.push_ok("");
            r_both.push_ok("");
            r_both.push_ok("");
            let rep_both = execute_watch_dyn_with_cargo(
                &opts_both_none,
                &mut r_both,
                &clock,
                &temp_id,
                &drain,
                &interrupt,
                "cargo",
            )
            .ok()?;
            let expected_common =
                CommonGitDir::try_new(common_git.to_string_lossy().into_owned()).ok()?;
            assert_eq!(
                rep_both.scratch_dir,
                default_watch_scratch_dir(&expected_common, &dir).ok()?
            );
            assert_eq!(rep_both.signal_log_path, default_signal_log_path(&expected_common).ok()?);
            assert_eq!(rep_both.stop_reason, WatchStopReason::CompletedOnce);
            assert_eq!(rep_both.signals_emitted, 1);
            assert_eq!(rep_both.cleaned_worktrees, 1);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_explicit_scratch_with_default_log_and_seq_continuation() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("exec-dyn-cargo-sc");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);
            let common_git = dir.join("repo-common-git");
            fs::create_dir_all(&common_git).ok()?;

            let expected_common =
                CommonGitDir::try_new(common_git.to_string_lossy().into_owned()).ok()?;
            let default_log = default_signal_log_path(&expected_common).ok()?;
            let v2_line =
                include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl")
                    .lines()
                    .next()?;
            fs::create_dir_all(Path::new(default_log.as_str()).parent()?).ok()?;
            fs::write(default_log.as_str(), format!("{v2_line}\n")).ok()?;

            let explicit_scratch =
                WatchScratchDir::try_new(dir.join("exp-sc").to_string_lossy().into_owned()).ok()?;
            let mut opts_sc_only = make_watch_options(Some(explicit_scratch.clone()), None)?;
            opts_sc_only.max_passes = WatchMaxPasses::const_new::<1>();
            let mut r_sc = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_sc.push_ok(&format!("{}\n", common_git.to_string_lossy()));
            r_sc.push_ok(&format!("{OID_A}\n"));
            r_sc.push_worktree_add_ok();
            r_sc.push_ok("");
            r_sc.push_ok("");
            r_sc.push_ok("");
            let rep_sc = execute_watch_dyn_with_cargo(
                &opts_sc_only,
                &mut r_sc,
                &clock,
                &temp_id,
                &drain,
                &interrupt,
                "cargo",
            )
            .ok()?;
            assert_eq!(rep_sc.scratch_dir, explicit_scratch);
            assert_eq!(rep_sc.signals_emitted, 1);
            let (replayed, _) = load_signal_log(Path::new(rep_sc.signal_log_path.as_str())).ok()?;
            assert_eq!(replayed.len(), 2);
            assert_eq!(*replayed[1].event_id.seq(), 2);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_lock_contention_log_hydration_and_stale_cleanup() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("exec-dyn-cargo-2");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);
            let common_git = dir.join("repo-common-git");
            fs::create_dir_all(&common_git).ok()?;
            let explicit_scratch =
                WatchScratchDir::try_new(dir.join("exp-sc").to_string_lossy().into_owned()).ok()?;
            let exp_log =
                SignalLogPath::try_new(dir.join("exp.jsonl").to_string_lossy().into_owned())
                    .ok()?;
            let opts_both_some =
                make_watch_options(Some(explicit_scratch.clone()), Some(exp_log.clone()))?;
            let held_lock = LockedWatchScratchDir::acquire(explicit_scratch.clone()).ok()?;
            let mut r_idle = ScriptedWatchRunner::new(Arc::clone(&clock));
            assert!(matches!(
                execute_watch_dyn_with_cargo(
                    &opts_both_some,
                    &mut r_idle,
                    &clock,
                    &temp_id,
                    &drain,
                    &interrupt,
                    "cargo"
                ),
                Err(RunnerError::ScratchDirLocked { .. })
            ));
            drop(held_lock);

            fs::write(exp_log.as_str(), "{corrupt}\n").ok()?;
            assert!(
                execute_watch_dyn_with_cargo(
                    &opts_both_some,
                    &mut r_idle,
                    &clock,
                    &temp_id,
                    &drain,
                    &interrupt,
                    "cargo"
                )
                .is_err()
            );
            fs::remove_file(exp_log.as_str()).ok()?;

            // Loop error propagates after clearing build cache.
            r_idle.push_fail(128, "rev-parse fail");
            assert!(
                execute_watch_dyn_with_cargo(
                    &opts_both_some,
                    &mut r_idle,
                    &clock,
                    &temp_id,
                    &drain,
                    &interrupt,
                    "cargo"
                )
                .is_err()
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_non_watch_producer_filter_and_stale_worktree_cleanup() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("exec-dyn-cargo-3");
            let clock = Arc::new(ManualClock::new());
            let drain = ManualDrainWait::new(Arc::clone(&clock));
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let interrupt = AtomicBool::new(false);
            let common_git = dir.join("repo-common-git");
            fs::create_dir_all(&common_git).ok()?;
            let explicit_scratch =
                WatchScratchDir::try_new(dir.join("exp-sc").to_string_lossy().into_owned()).ok()?;
            let exp_log =
                SignalLogPath::try_new(dir.join("exp.jsonl").to_string_lossy().into_owned())
                    .ok()?;
            let opts_both_some =
                make_watch_options(Some(explicit_scratch.clone()), Some(exp_log.clone()))?;

            // Stale worktree cleaned on startup, plus non-watch producer records ignored in last_seq.
            let other_producer_line =
                include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl")
                    .lines()
                    .next()?
                    .replacen("\"producer\":7", "\"producer\":9", 1);
            fs::write(exp_log.as_str(), format!("{other_producer_line}\n")).ok()?;
            let stale_wt =
                Path::new(explicit_scratch.as_str()).join(format!("{WATCH_WORKTREE_PREFIX}old"));
            fs::create_dir_all(&stale_wt).ok()?;
            let mut opts_none_sc = make_watch_options(None, Some(exp_log.clone()))?;
            opts_none_sc.max_passes = WatchMaxPasses::const_new::<1>();
            let mut r_ns = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_ns.push_ok(&format!("{}\n", common_git.to_string_lossy()));
            r_ns.push_ok(&format!("{OID_B}\n"));
            r_ns.push_worktree_add_ok();
            r_ns.push_ok("");
            r_ns.push_ok("");
            r_ns.push_ok("");
            let rep_ns = execute_watch_dyn_with_cargo(
                &opts_none_sc,
                &mut r_ns,
                &clock,
                &temp_id,
                &drain,
                &interrupt,
                "cargo",
            )
            .ok()?;
            assert_eq!(rep_ns.signal_log_path, exp_log);
            let (recs_ns, _) = load_signal_log(Path::new(exp_log.as_str())).ok()?;
            // Producer 9 record ignored -> WATCH_PRODUCER_ID starts at seq 1!
            assert_eq!(*recs_ns[1].event_id.producer(), WATCH_PRODUCER_ID);
            assert_eq!(*recs_ns[1].event_id.seq(), 1);

            let mut opts_cleanup = opts_both_some;
            opts_cleanup.max_passes = WatchMaxPasses::const_new::<1>();
            let mut r_cl = ScriptedWatchRunner::new(Arc::clone(&clock));
            r_cl.push_ok(""); // stale remove
            r_cl.push_ok(""); // stale prune
            r_cl.push_ok(&format!("{OID_A}\n"));
            r_cl.push_worktree_add_ok();
            r_cl.push_ok("");
            r_cl.push_ok("");
            r_cl.push_ok("");
            let rep_cl = execute_watch_dyn_with_cargo(
                &opts_cleanup,
                &mut r_cl,
                &clock,
                &temp_id,
                &drain,
                &interrupt,
                "cargo",
            )
            .ok()?;
            assert!(!stale_wt.exists());
            assert_eq!(rep_cl.cleaned_worktrees, 2);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn replays_shared_log_and_avoids_watch_producer_seq_collision() {
        use symbiote_babl::{HumanRulingPayload, HumanVerdict, RationaleText, SignalEvent};
        use symbiote_babl_runner::babl_f::BABLF_HUMAN_RULING_PRODUCER_ID;
        use symbiote_runtime::encode_babl_signal_record;

        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("exec-dyn-cargo-shared");
            let log_file = dir.join("signals.jsonl");
            let scratch = dir.join("scratch");
            let mut opts = make_watch_options(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok(),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok(),
            )?;
            opts.max_passes = WatchMaxPasses::const_new::<1>();

            let clock = Arc::new(ManualClock::new());
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let interrupt = AtomicBool::new(false);
            let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));

            // Seed a shared log with: watch record 7:1, ruling 14:1 on 7:1, and a BablSignalLogRecord under WATCH_PRODUCER_ID 7:5.
            let v2_watch =
                include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v2.jsonl");
            let first_watch_line = v2_watch.lines().next()?;
            let (first_recs, mut causal) = parse_and_replay_signal_log(first_watch_line).ok()?;
            let ruling_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Rejected,
                commit_oid: first_recs[0].event.commit_oid().clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![first_recs[0].event_id]).ok()?,
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: first_recs[0].event_id,
                    verdict: HumanVerdict::Rejected,
                    rationale: RationaleText::try_new("ruled out".to_owned()).ok()?,
                    trade_off: None,
                    rule_transitions: None,
                }),
            })
            .ok()?;
            let ruling_acc = causal
                .admit(EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 1).ok()?, ruling_ev)
                .ok()?;
            let watch_prod_babl_ev = parse_signal_event_params(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L3,
                status: ClaimStatus::Observed,
                commit_oid: GitOid::try_new(OID_B).ok()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new("babl watch producer".to_owned()).ok()?,
                    target_layer: Some(PreventionLayer::DeterministicTool),
                    witness: None,
                }),
            })
            .ok()?;
            let watch_prod_acc = causal
                .admit(EventId::try_new(WATCH_PRODUCER_ID, 5).ok()?, watch_prod_babl_ev)
                .ok()?;
            fs::write(
                &log_file,
                format!(
                    "{first_watch_line}\n{}\n{}\n",
                    encode_babl_signal_record(&ruling_acc),
                    encode_babl_signal_record(&watch_prod_acc),
                ),
            )
            .ok()?;

            runner.push_ok(&format!("{OID_A}\n"));
            runner.push_worktree_add_ok();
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
            )
            .ok()?;
            assert_eq!(report.signals_emitted, 1);
            assert_eq!(report.passes[0].event_id, EventId::try_new(WATCH_PRODUCER_ID, 6).ok());

            let (recs_after, log_after) = load_signal_log(&log_file).ok()?;
            assert_eq!(recs_after.len(), 2);
            assert_eq!(log_after.len(), 4);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_invalid_cargo_paths_and_loop_errors() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("exec-dyn-cargo-errs");
            let log_file = dir.join("signals.jsonl");
            let scratch = dir.join("scratch");
            let mut opts = make_watch_options(
                WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok(),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok(),
            )?;
            opts.max_passes = WatchMaxPasses::const_new::<1>();

            let clock = Arc::new(ManualClock::new());
            let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let interrupt = AtomicBool::new(false);
            let run = |o: &WatchOptions, r: &mut ScriptedWatchRunner, t: &ManualTempIdPort, bin| {
                execute_watch_dyn_with_cargo(o, r, &*clock, t, &wait, &interrupt, bin).is_err()
            };

            let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
            assert!(run(&opts, &mut runner, &ids, ""));

            let mut dir_log_opts = opts.clone();
            dir_log_opts.signal_log_path =
                SignalLogPath::try_new(dir.to_string_lossy().into_owned()).ok();
            assert!(run(&dir_log_opts, &mut runner, &ids, "cargo"));

            let mut fail_runner = ScriptedWatchRunner::new(Arc::clone(&clock));
            fail_runner.push_fail(128, "fatal: bad ref");
            assert!(run(&opts, &mut fail_runner, &ids, "cargo"));

            let mut none_log_opts = opts.clone();
            none_log_opts.signal_log_path = None;
            let mut git_err_runner = ScriptedWatchRunner::new(Arc::clone(&clock));
            git_err_runner.push_fail(128, "not a repo");
            assert!(run(&none_log_opts, &mut git_err_runner, &ids, "cargo"));

            let mut none_scratch_opts = opts.clone();
            none_scratch_opts.scratch_dir = None;
            let bad_ids = ManualTempIdPort::new(PathBuf::from("bad\nroot"), NonZeroU32::MIN);
            runner.push_ok(".git\n");
            assert!(run(&none_scratch_opts, &mut runner, &bad_ids, "cargo"));

            let blocker = dir.join("scratch-is-file");
            fs::write(&blocker, "not-a-dir").ok()?;
            let mut bad_scratch_opts = opts;
            bad_scratch_opts.scratch_dir =
                WatchScratchDir::try_new(blocker.to_string_lossy().into_owned()).ok();
            assert!(run(&bad_scratch_opts, &mut runner, &ids, "cargo"));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod map_watch_scratch_lock_error {
    use super::*;

    #[test]
    fn maps_would_block_to_scratch_dir_locked_and_io_to_runner_io() {
        let locked = map_watch_scratch_lock_error("/tmp/watch/repo", fs::TryLockError::WouldBlock);
        assert_eq!(
            locked,
            RunnerError::ScratchDirLocked { scratch_dir: "/tmp/watch/repo".to_owned() }
        );
        assert!(locked.to_string().contains("/tmp/watch/repo"));
        assert!(locked.to_string().contains("already locked"));

        let io_err = map_watch_scratch_lock_error(
            "/tmp/watch/repo",
            fs::TryLockError::Error(io::Error::other("unsupported fs")),
        );
        assert!(matches!(
            io_err,
            RunnerError::Io { operation: "lock watch scratch directory", ref detail }
                if detail.contains("unsupported fs")
        ));
    }
}

mod resolve_absolute_scratch_dir_with {
    use super::*;

    #[test]
    fn resolves_absolute_paths_and_rejects_io_relative_non_utf8_and_overlimit_paths() {
        let resolved = resolve_absolute_scratch_dir_with(Path::new("rel/scratch"), |raw| {
            Ok(PathBuf::from("/abs/root").join(raw))
        });
        assert_eq!(resolved.as_ref().map(WatchScratchDir::as_str), Ok("/abs/root/rel/scratch"));

        let io_err = resolve_absolute_scratch_dir_with(Path::new("rel/scratch"), |_| {
            Err(io::Error::other("cwd unavailable"))
        });
        assert!(matches!(
            io_err,
            Err(RunnerError::Io { operation: "absolutize scratch directory", ref detail })
                if detail.contains("cwd unavailable")
        ));

        let rel_err = resolve_absolute_scratch_dir_with(Path::new("still/relative"), |raw| {
            Ok(raw.to_path_buf())
        });
        assert!(matches!(
            rel_err,
            Err(RunnerError::InvalidConfig { field: "scratch_dir", ref detail })
                if detail.contains("must be absolute")
        ));

        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            let utf8_err = resolve_absolute_scratch_dir_with(Path::new("rel/scratch"), |_| {
                Ok(PathBuf::from(OsString::from_vec(vec![b'/', 0xff, b'x'])))
            });
            assert!(matches!(
                utf8_err,
                Err(RunnerError::InvalidConfig { field: "scratch_dir", ref detail })
                    if detail.contains("UTF-8")
            ));
        }

        let over_err = resolve_absolute_scratch_dir_with(Path::new("rel/scratch"), |_| {
            Ok(PathBuf::from(format!("/{}", "a".repeat(4096))))
        });
        assert!(matches!(over_err, Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })));
    }
}

mod resolve_absolute_scratch_dir {
    use super::*;

    #[test]
    fn absolutizes_relative_and_absolute_paths_and_fails_closed_on_invalid_paths() {
        let checked = (|| -> Option<()> {
            let rel = Path::new("target/unit-resolve-abs-scratch");
            let expected_rel = std::path::absolute(rel).ok()?;
            let resolved_rel = resolve_absolute_scratch_dir(rel).ok()?;
            assert!(Path::new(resolved_rel.as_str()).is_absolute());
            assert_eq!(Path::new(resolved_rel.as_str()), expected_rel.as_path());

            let abs = Path::new("/tmp/unit-resolve-abs-scratch");
            let resolved_abs = resolve_absolute_scratch_dir(abs).ok()?;
            assert_eq!(resolved_abs.as_str(), "/tmp/unit-resolve-abs-scratch");

            assert!(matches!(
                resolve_absolute_scratch_dir(Path::new("")),
                Err(RunnerError::Io { operation: "absolutize scratch directory", .. })
            ));
            let oversized = "a".repeat(4096);
            assert!(matches!(
                resolve_absolute_scratch_dir(Path::new(&oversized)),
                Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
            ));
            assert!(matches!(
                resolve_absolute_scratch_dir(Path::new("bad\ndir")),
                Err(RunnerError::InvalidConfig { field: "scratch_dir", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod plan_round_robin_selection {
    use super::*;

    #[test]
    fn allocates_round_robin_across_empty_under_exact_over_and_saturated_counts() {
        // Empty input and zero limit.
        assert_eq!(
            plan_round_robin_selection(&[], 64),
            RoundRobinSelection {
                picks: Vec::new(),
                taken_per_track: Vec::new(),
                total_printed: 0,
                omitted_count: 0,
            }
        );
        assert_eq!(
            plan_round_robin_selection(&[3, 2], 0),
            RoundRobinSelection {
                picks: Vec::new(),
                taken_per_track: vec![0, 0],
                total_printed: 5,
                omitted_count: 5,
            }
        );

        // Under limit with mixed counts including a zero-count entry.
        let under = plan_round_robin_selection(&[0, 2, 1], 10);
        assert_eq!(under.picks, vec![(1, 0), (2, 0), (1, 1)]);
        assert_eq!(under.taken_per_track, vec![0, 2, 1]);
        assert_eq!((under.total_printed, under.omitted_count), (3, 0));

        // Exact limit: every printed failure is selected with zero omitted.
        let exact = plan_round_robin_selection(&[2, 2], 4);
        assert_eq!(exact.picks, vec![(0, 0), (1, 0), (0, 1), (1, 1)]);
        assert_eq!(exact.taken_per_track, vec![2, 2]);
        assert_eq!((exact.total_printed, exact.omitted_count), (4, 0));

        // Partial final round (9 tracks x 8 failures, limit 64).
        let nine = plan_round_robin_selection(&[8; 9], MAX_PARSED_DST_FAILURES);
        assert_eq!(nine.picks.len(), MAX_PARSED_DST_FAILURES);
        assert_eq!(nine.total_printed, 72);
        assert_eq!(nine.omitted_count, 8);
        assert_eq!(nine.taken_per_track, vec![8, 7, 7, 7, 7, 7, 7, 7, 7]);
        assert_eq!(nine.picks[0], (0, 0));
        assert_eq!(nine.picks[8], (8, 0));
        assert_eq!(nine.picks[63], (0, 7));

        // Uneven counts where track 0 exhausts early and track 1 overflows.
        let uneven = plan_round_robin_selection(&[1, 5], 4);
        assert_eq!(uneven.picks, vec![(0, 0), (1, 0), (1, 1), (1, 2)]);
        assert_eq!(uneven.taken_per_track, vec![1, 3]);
        assert_eq!((uneven.total_printed, uneven.omitted_count), (6, 2));

        // More tracks than limit: first `limit` tracks get 1, rest get 0.
        let wide = plan_round_robin_selection(&[1, 1, 1, 1, 1], 3);
        assert_eq!(wide.picks, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(wide.taken_per_track, vec![1, 1, 1, 0, 0]);
        assert_eq!((wide.total_printed, wide.omitted_count), (5, 2));

        // Overflowing total saturates cleanly at usize::MAX.
        let saturated = plan_round_robin_selection(&[usize::MAX, 1], 4);
        assert_eq!(saturated.picks, vec![(0, 0), (1, 0), (0, 1), (0, 2)]);
        assert_eq!(saturated.taken_per_track, vec![3, 1]);
        assert_eq!(saturated.total_printed, usize::MAX);
        assert_eq!(saturated.omitted_count, usize::MAX - 4);
    }
}

mod dst_failure_overflow {
    use super::*;

    mod format_summary_detail {
        use super::*;

        #[test]
        fn formats_counts_omitted_tracks_and_optional_artifact_digest() {
            let overflow = DstFailureOverflow {
                total_printed: 72,
                recorded: 64,
                omitted: 8,
                omitted_tracks: vec!["t1".to_owned(), "t2".to_owned()],
            };
            assert_eq!(
                overflow.format_summary_detail(None),
                "72 printed DST failures (64 recorded, 8 omitted); omitted_tracks(2)=t1,t2"
            );
            let digest = ArtifactDigest::sha256_from_bytes(b"overflow-artifact").expect("digest");
            assert_eq!(
                overflow.format_summary_detail(Some(&digest)),
                format!(
                    "72 printed DST failures (64 recorded, 8 omitted); omitted_tracks(2)=t1,t2 artifact={}",
                    digest.as_str()
                )
            );
        }
    }
}

mod parse_dst_failures {
    use core::fmt::Write as _;

    use super::*;

    #[test]
    fn counts_all_printed_failures_selects_round_robin_and_reports_overflow() {
        // Empty and non-matching lines produce zero failures and no overflow.
        let empty = parse_dst_failures("Compiling...\n", "ignored\n");
        assert_eq!(
            empty,
            ParsedDstFailures { selected: Vec::new(), total_printed: 0, overflow: None }
        );

        // Deduplicates across stdout and stderr and selects round-robin across tracks.
        let alpha_first =
            "DST-FAILURE track=alpha seed=10 trials=1 repeats=true replay=\"r a0\" error=E";
        let alpha_second =
            "DST-FAILURE track=alpha seed=11 trials=1 repeats=true replay=\"r a1\" error=E";
        let beta_first =
            "DST-FAILURE track=beta seed=20 trials=1 repeats=true replay=\"r b0\" error=E";
        let under = parse_dst_failures(
            &format!("{alpha_first}\n{alpha_second}\n{beta_first}\n"),
            alpha_first,
        );
        assert_eq!(under.total_printed, 3);
        assert_eq!(under.overflow, None);
        let tracks_seeds: Vec<(&str, u64)> =
            under.selected.iter().map(|w| (w.track.as_str(), w.seed())).collect();
        assert_eq!(tracks_seeds, vec![("alpha", 10), ("beta", 20), ("alpha", 11)]);

        // Exactly MAX_PARSED_DST_FAILURES produces no overflow.
        let mut exact_text = String::new();
        for seed in 0..MAX_PARSED_DST_FAILURES {
            let _ = writeln!(
                exact_text,
                "DST-FAILURE track=solo seed={seed} trials=1 repeats=true replay=\"r {seed}\" error=E"
            );
        }
        let exact = parse_dst_failures(&exact_text, "");
        assert_eq!(exact.total_printed, MAX_PARSED_DST_FAILURES);
        assert_eq!(exact.selected.len(), MAX_PARSED_DST_FAILURES);
        assert_eq!(exact.overflow, None);

        // 9 tracks x 8 failures = 72 printed: t0 gets all 8, t1..=t8 get 7 and are listed as omitted.
        let mut nine_text = String::new();
        for track in 0..9u8 {
            for seed in 0..8u64 {
                let _ = writeln!(
                    nine_text,
                    "DST-FAILURE track=t{track} seed={seed} trials=1 repeats=true replay=\"r\" error=E"
                );
            }
        }
        let nine = parse_dst_failures(&nine_text, "");
        assert_eq!(nine.total_printed, 72);
        assert_eq!(nine.selected.len(), MAX_PARSED_DST_FAILURES);
        assert_eq!(
            nine.overflow,
            Some(DstFailureOverflow {
                total_printed: 72,
                recorded: MAX_PARSED_DST_FAILURES,
                omitted: 8,
                omitted_tracks: (1..9u8).map(|t| format!("t{t}")).collect(),
            })
        );

        // 70 distinct tracks x 2 failures = 140 printed: zero-witness tracks t64..=t69 precede
        // partial tracks t0..=t63 in omitted_tracks so unrepresented tracks are never hidden.
        let mut seventy_text = String::new();
        for track in 0..70u8 {
            for seed in 0..2u64 {
                let _ = writeln!(
                    seventy_text,
                    "DST-FAILURE track=t{track} seed={seed} trials=1 repeats=true replay=\"r\" error=E"
                );
            }
        }
        let seventy = parse_dst_failures(&seventy_text, "");
        assert_eq!(seventy.total_printed, 140);
        assert_eq!(seventy.selected.len(), MAX_PARSED_DST_FAILURES);
        let overflow = seventy.overflow.expect("overflow expected for 140 printed failures");
        assert_eq!(overflow.total_printed, 140);
        assert_eq!(overflow.recorded, MAX_PARSED_DST_FAILURES);
        assert_eq!(overflow.omitted, 140 - MAX_PARSED_DST_FAILURES);
        let expected_tracks: Vec<String> =
            (64..70u8).chain(0..64u8).map(|t| format!("t{t}")).collect();
        assert_eq!(overflow.omitted_tracks, expected_tracks);
    }
}

mod parse_dst_failure_records {
    use core::fmt::Write as _;

    use super::*;

    #[test]
    fn returns_round_robin_selected_witnesses_capped_at_limit() {
        let mut out = String::new();
        for track in 0..9u8 {
            for seed in 0..8u64 {
                let _ = writeln!(
                    out,
                    "DST-FAILURE track=t{track} seed={seed} trials=1 repeats=true replay=\"r\" error=E"
                );
            }
        }
        let duplicate = "DST-FAILURE track=t0 seed=0 trials=1 repeats=true replay=\"r\" error=E";
        let records = parse_dst_failure_records(&out, duplicate);
        assert_eq!(records.len(), MAX_PARSED_DST_FAILURES);
        let first_round: Vec<(&str, u64)> =
            records[..9].iter().map(|w| (w.track.as_str(), w.seed())).collect();
        assert_eq!(
            first_round,
            vec![
                ("t0", 0),
                ("t1", 0),
                ("t2", 0),
                ("t3", 0),
                ("t4", 0),
                ("t5", 0),
                ("t6", 0),
                ("t7", 0),
                ("t8", 0),
            ]
        );
    }
}

mod run_git_command_with_program {
    use super::*;

    #[test]
    fn returns_stdout_on_success_and_fails_closed_on_invalid_program_io_or_nonzero()
    -> Result<(), String> {
        let clock = Arc::new(ManualClock::new());
        let mut runner = ScriptedWatchRunner::new(Arc::clone(&clock));
        let repo = WatchRepoPath::try_new("/tmp/repo".to_owned()).map_err(|e| e.to_string())?;
        let timeout = CliTimeoutSecs::const_new::<5>();

        runner.push_ok("ok-output\n");
        let out = run_git_command_with_program(
            &mut runner,
            "git",
            &repo,
            vec!["status".to_owned()],
            timeout,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(out, "ok-output\n");
        assert_eq!(runner.calls[0].spec.args.as_slice(), ["-C", "/tmp/repo", "status"]);

        let bad_prog = run_git_command_with_program(&mut runner, "", &repo, vec![], timeout)
            .err()
            .ok_or("empty program must fail")?;
        assert!(matches!(bad_prog, RunnerError::InvalidConfig { .. }));

        runner.push_step(ScriptedStep::TimedOut(timeout));
        let io_err = run_git_command_with_program(&mut runner, "git", &repo, vec![], timeout)
            .err()
            .ok_or("runner error must fail")?;
        assert!(matches!(io_err, RunnerError::Io { .. }));

        runner.push_fail(128, "fatal: bad ref\n");
        let nz_err = run_git_command_with_program(&mut runner, "git", &repo, vec![], timeout)
            .err()
            .ok_or("non-zero git exit must fail")?;
        assert!(nz_err.to_string().contains("fatal: bad ref"));
        Ok(())
    }
}

mod format_pass_summary {
    use super::*;

    #[test]
    fn produces_valid_escaped_signal_summary_for_ascii_non_ascii_control_and_overlong_details()
    -> Result<(), String> {
        let oid = GitOid::try_new(OID_A).map_err(|e| e.to_string())?;
        let base = format_pass_summary(
            WatchPassKind::StaticVerify,
            WatchPassOutcome::HarnessFailed,
            &oid,
            None,
        );
        assert_eq!(base.as_str(), "sym watch static_verify harness_failed on commit 0123456789ab");

        let blank_detail = format_pass_summary(
            WatchPassKind::StaticVerify,
            WatchPassOutcome::HarnessFailed,
            &oid,
            Some(" \x07\t\n\u{85} "),
        );
        assert_eq!(blank_detail, base);

        let unicode = format_pass_summary(
            WatchPassKind::DstSweep,
            WatchPassOutcome::OracleFailed,
            &oid,
            Some("  ╭─ café │ 😀 \t\u{85} ─╯  "),
        );
        assert_eq!(
            unicode.as_str(),
            "sym watch dst_sweep oracle_failed on commit 0123456789ab: \\u{256d}\\u{2500} caf\\u{e9} \\u{2502} \\u{1f600}    \\u{2500}\\u{256f}"
        );

        let prefix_with_sep = base.as_str().len() + 2;
        let fill = MAX_SIGNAL_SUMMARY_BYTES - prefix_with_sep - 3;
        let boundary = format!("{}éZ", "a".repeat(fill));
        let bounded = format_pass_summary(
            WatchPassKind::StaticVerify,
            WatchPassOutcome::HarnessFailed,
            &oid,
            Some(&boundary),
        );
        assert_eq!(bounded.as_str().len(), MAX_SIGNAL_SUMMARY_BYTES - 3);
        assert!(!bounded.as_str().contains("\\u{"));
        Ok(())
    }
}

mod parse_dst_failure_line {
    use super::*;

    #[test]
    fn maps_embedded_controls_to_spaces_trims_outer_whitespace_and_rejects_malformed()
    -> Result<(), String> {
        let single_line = "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true \
            replay=\"cargo xtask dst --start-seed 3\" error=left\u{85}right";
        let single =
            parse_dst_failure_line(single_line).ok_or("single-seed line with C1 must parse")?;
        assert_eq!(single.track, "power_loss");
        assert_eq!(single.scope, DstFailureScope::SingleSeed { seed: 3, repeats: true });
        assert_eq!(single.trials.get(), 8);
        assert_eq!(single.replay, "cargo xtask dst --start-seed 3");
        assert_eq!(single.error, "left right");

        let outer_ctrl_line = "  DST-FAILURE track=continuous_sweep start_seed=5000 seeds=25 \
            trials=4 replay=\"cargo xtask dst --start-seed 5000\" \
            error=\u{85}\tleft\x07right\u{9f}\n  ";
        let window = parse_dst_failure_line(outer_ctrl_line)
            .ok_or("whole-window line with outer controls must parse")?;
        assert_eq!(window.track, "continuous_sweep");
        assert_eq!(
            window.scope,
            DstFailureScope::WholeWindow {
                start_seed: 5000,
                seeds: NonZeroU32::new(25).ok_or("non-zero seeds")?,
            }
        );
        assert_eq!(window.trials.get(), 4);
        assert_eq!(window.replay, "cargo xtask dst --start-seed 5000");
        assert_eq!(window.error, "left right");

        for bad in [
            "Compiling symbiote-sim v0.0.0",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"unclosed error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"   \" error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\x07\" error=Oracle",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\" missing_err",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\" error=\x07",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\" error=\u{85}",
            "DST-FAILURE track=power_loss seed=3 trials=8 repeats=true replay=\"cmd\" error=   ",
            "DST-FAILURE badtoken seed=3 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track= seed=3 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=bad\x07 seed=3 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=bad trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t start_seed=bad seeds=5 trials=8 replay=\"cmd\" error=E",
            "DST-FAILURE track=t start_seed=1 seeds=0 trials=8 replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 trials=0 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 trials=8 repeats=maybe replay=\"cmd\" error=E",
            "DST-FAILURE track=t extra=1 seed=1 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 start_seed=1 seeds=2 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 trials=8 replay=\"cmd\" error=E",
            "DST-FAILURE seed=1 trials=8 repeats=true replay=\"cmd\" error=E",
            "DST-FAILURE track=t seed=1 repeats=true replay=\"cmd\" error=E",
        ] {
            assert_eq!(parse_dst_failure_line(bad), None, "unexpectedly parsed: {bad}");
        }
        Ok(())
    }
}

mod plan_cycle_passes {
    use super::*;

    const EXPECTED_MAX_CONSECUTIVE_HARNESS_FAILURES: u8 = 3;
    const EXPECTED_MAX_SEED_CURSOR: u64 = 1_000_000_000;

    #[test]
    fn skips_periodic_probes_without_dst_pass_and_preserves_scheduled_probe_cadences()
    -> Result<(), String> {
        let mut opts = make_watch_options(None, None).ok_or("watch options")?;
        let fresh = CommitExplorationState::default();

        // Single-pass max_passes=4 schedules all four passes on an unexhausted commit.
        opts.max_passes = WatchMaxPasses::const_new::<4>();
        assert_eq!(
            plan_cycle_passes(&opts, &fresh),
            vec![
                WatchPassKind::StaticVerify,
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );

        // Single-pass max_passes=3 includes coverage probe but not mutants probe.
        opts.max_passes = WatchMaxPasses::const_new::<3>();
        assert_eq!(
            plan_cycle_passes(&opts, &fresh),
            vec![WatchPassKind::StaticVerify, WatchPassKind::DstSweep, WatchPassKind::DstCovProbe]
        );

        // Verify-only (--max-passes 1) skips DST and periodic probes on both first and later cycles.
        opts.exploration_mode = WatchExplorationMode::Continuous;
        opts.max_passes = WatchMaxPasses::const_new::<1>();
        opts.cov_probe_every = Some(WatchProbeCadence::const_new::<1>());
        opts.mutants_probe_every = Some(WatchProbeCadence::const_new::<1>());
        assert_eq!(plan_cycle_passes(&opts, &fresh), vec![WatchPassKind::StaticVerify]);
        let verified_idle =
            CommitExplorationState { static_verified: true, ..CommitExplorationState::default() };
        assert_eq!(plan_cycle_passes(&opts, &verified_idle), []);
        opts.exploration_mode = WatchExplorationMode::SinglePass;
        assert_eq!(plan_cycle_passes(&opts, &fresh), vec![WatchPassKind::StaticVerify]);

        // Exhausted seed window space (1_000_000_001 and u64::MAX) skips DST and periodic probes.
        opts.exploration_mode = WatchExplorationMode::Continuous;
        opts.max_passes = WatchMaxPasses::const_new::<2>();
        for exhausted_seed in [EXPECTED_MAX_SEED_CURSOR + 1, u64::MAX] {
            let exhausted_fresh = CommitExplorationState {
                next_seed: exhausted_seed,
                completed_windows: 0,
                static_verified: false,
                ..CommitExplorationState::default()
            };
            assert_eq!(
                plan_cycle_passes(&opts, &exhausted_fresh),
                vec![WatchPassKind::StaticVerify]
            );
            let exhausted_verified = CommitExplorationState {
                next_seed: exhausted_seed,
                completed_windows: 1,
                static_verified: true,
                ..CommitExplorationState::default()
            };
            assert_eq!(plan_cycle_passes(&opts, &exhausted_verified), []);
        }

        // @WATCH-07 preserved: --max-passes 2 with periodic cadences schedules probes when DST runs.
        opts.max_passes = WatchMaxPasses::const_new::<2>();
        opts.cov_probe_every = Some(WatchProbeCadence::const_new::<1>());
        opts.mutants_probe_every = Some(WatchProbeCadence::const_new::<2>());
        assert_eq!(
            plan_cycle_passes(&opts, &fresh),
            vec![WatchPassKind::StaticVerify, WatchPassKind::DstSweep, WatchPassKind::DstCovProbe]
        );
        let after_window_1 = CommitExplorationState {
            next_seed: 10,
            completed_windows: 1,
            static_verified: true,
            ..CommitExplorationState::default()
        };
        assert_eq!(
            plan_cycle_passes(&opts, &after_window_1),
            vec![
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );

        // Non-matching cov cadence skips DstCovProbe while keeping DstSweep.
        opts.cov_probe_every = Some(WatchProbeCadence::const_new::<2>());
        assert_eq!(
            plan_cycle_passes(&opts, &fresh),
            vec![WatchPassKind::StaticVerify, WatchPassKind::DstSweep]
        );

        // Last valid seed cursor (1_000_000_000) and saturated completed_windows (u32::MAX).
        let at_max_seed_and_window = CommitExplorationState {
            next_seed: EXPECTED_MAX_SEED_CURSOR,
            completed_windows: u32::MAX,
            static_verified: true,
            ..CommitExplorationState::default()
        };
        opts.cov_probe_every = Some(WatchProbeCadence::const_new::<1>());
        opts.mutants_probe_every = Some(WatchProbeCadence::const_new::<2>());
        assert_eq!(
            plan_cycle_passes(&opts, &at_max_seed_and_window),
            vec![WatchPassKind::DstSweep, WatchPassKind::DstCovProbe]
        );

        // Continuous mode without periodic cadences omits initial-only probes after static verification.
        opts.max_passes = WatchMaxPasses::const_new::<4>();
        opts.cov_probe_every = None;
        opts.mutants_probe_every = None;
        assert_eq!(plan_cycle_passes(&opts, &after_window_1), vec![WatchPassKind::DstSweep]);
        Ok(())
    }

    #[test]
    fn periodic_cadence_replaces_only_its_own_initial_budget_probe() -> Result<(), String> {
        let mut opts = make_watch_options(None, None).ok_or("watch options")?;
        let fresh = CommitExplorationState::default();
        opts.exploration_mode = WatchExplorationMode::Continuous;
        opts.max_passes = WatchMaxPasses::const_new::<4>();

        opts.cov_probe_every = Some(WatchProbeCadence::const_new::<2>());
        opts.mutants_probe_every = None;
        assert_eq!(
            plan_cycle_passes(&opts, &fresh),
            vec![
                WatchPassKind::StaticVerify,
                WatchPassKind::DstSweep,
                WatchPassKind::DstMutantsProbe,
            ]
        );

        opts.cov_probe_every = None;
        opts.mutants_probe_every = Some(WatchProbeCadence::const_new::<2>());
        assert_eq!(
            plan_cycle_passes(&opts, &fresh),
            vec![WatchPassKind::StaticVerify, WatchPassKind::DstSweep, WatchPassKind::DstCovProbe]
        );
        Ok(())
    }

    #[test]
    fn harness_failure_limit_permits_second_retry_and_halts_on_third() -> Result<(), String> {
        let mut opts = make_watch_options(None, None).ok_or("watch options")?;
        opts.exploration_mode = WatchExplorationMode::Continuous;
        opts.max_passes = WatchMaxPasses::const_new::<4>();
        opts.cov_probe_every = Some(WatchProbeCadence::const_new::<1>());
        opts.mutants_probe_every = Some(WatchProbeCadence::const_new::<1>());

        let last_retry = CommitExplorationState {
            consecutive_harness_failures: EXPECTED_MAX_CONSECUTIVE_HARNESS_FAILURES - 1,
            static_verified: true,
            ..CommitExplorationState::default()
        };
        assert_eq!(
            plan_cycle_passes(&opts, &last_retry),
            vec![
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );

        let halted = CommitExplorationState {
            consecutive_harness_failures: EXPECTED_MAX_CONSECUTIVE_HARNESS_FAILURES,
            ..CommitExplorationState::default()
        };
        assert_eq!(plan_cycle_passes(&opts, &halted), []);
        Ok(())
    }
}
