use core::num::{NonZeroU8, NonZeroU32};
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
    AffectedCrates, CausalParents, ClaimStatus, FormatVersion, GitOid, LinkedTags,
    ObservationPayload, PreventionLayer, SignalBody, SignalEventParams, SignalSource,
    SignalSummary, WorkStratum,
};
use symbiote_event_log::EventId;
use symbiote_runtime::{ManualClock, ManualDrainWait, ManualTempIdPort};
use verin::Predicate as _;

use super::{
    DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_MAX_PASSES, DEFAULT_WATCH_PASS_BUDGET_SECS,
    DEFAULT_WATCH_POLL_MS, DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO, GitRefName, MAX_WATCH_CYCLES,
    MAX_WATCH_PASSES, SafeGitRef, SafeGitRefError, SignalLogPath, SignalLogRecord,
    WATCH_PRODUCER_ID, WATCH_TARGET_PREFIX, WATCH_WORKTREE_PREFIX, WatchCycleLimit, WatchMaxCycles,
    WatchMaxPasses, WatchOptions, WatchPassBudgetSecs, WatchPassKind, WatchPassOutcome,
    WatchRepoPath, WatchScratchDir, WatchStopReason, append_signal_line_with_io,
    build_causal_parents, build_watch_command_spec, emit_signal_record_from_parts,
    encode_observation_record_json, execute_watch_dyn_with_cargo, execute_watch_with_ports,
    load_signal_log, next_watch_event_id, parse_and_replay_signal_log, parse_signal_event_params,
    parse_signal_log_path, parse_signal_summary, parse_watch_scratch_dir, parse_watch_working_dir,
    run_git_command_with_program, write_signal_line, write_signal_line_file,
};
use crate::cli::{OutputFormat, PollIntervalMs, SeedCount};
use crate::session::AppError;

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
        assert!(SignalLogPath::try_new("/tmp/x.jsonl".to_owned()).is_ok());

        let p1 = WatchMaxPasses::try_new(NonZeroU8::new(1)?).ok()?;
        let p2 = WatchMaxPasses::try_new(NonZeroU8::new(2)?).ok()?;
        assert_eq!(p1.as_u8(), 1);
        assert!(!p1.includes_dst());
        assert_eq!(p2.as_u8(), MAX_WATCH_PASSES);
        assert!(p2.includes_dst());
        assert!(WatchMaxPasses::try_new(NonZeroU8::new(3)?).is_err());
        assert_eq!(WatchMaxPasses::from_str("1"), Ok(p1));
        assert!(WatchMaxPasses::from_str("0").is_err());
        assert!(WatchMaxPasses::from_str("abc").is_err());
        assert!(WatchMaxPasses::from_str("3").is_err());

        let c1 = WatchMaxCycles::try_new(NonZeroU32::new(1)?).ok()?;
        let cmax = WatchMaxCycles::try_new(NonZeroU32::new(MAX_WATCH_CYCLES)?).ok()?;
        assert_eq!(c1.as_u32(), 1);
        assert_eq!(cmax.as_u32(), MAX_WATCH_CYCLES);
        assert!(WatchMaxCycles::try_new(NonZeroU32::new(MAX_WATCH_CYCLES + 1)?).is_err());
        assert_eq!(WatchMaxCycles::from_str("1"), Ok(c1));
        assert!(WatchMaxCycles::from_str("0").is_err());
        assert!(WatchMaxCycles::from_str("abc").is_err());
        assert!(WatchMaxCycles::from_str("100001").is_err());

        assert_eq!(
            WatchPassKind::members(),
            &[WatchPassKind::StaticVerify, WatchPassKind::DstSweep]
        );
        for &kind in WatchPassKind::members() {
            assert_eq!(WatchPassKind::from_str(kind.as_str()), Ok(kind));
            assert!(kind.authorizes_observed());
        }
        assert_eq!(WatchPassKind::StaticVerify.signal_source(), SignalSource::StaticVerify);
        assert_eq!(WatchPassKind::DstSweep.signal_source(), SignalSource::DstSweep);
        assert_eq!(WatchPassKind::StaticVerify.work_stratum(), WorkStratum::L3);
        assert_eq!(WatchPassKind::DstSweep.work_stratum(), WorkStratum::L2);
        assert_eq!(
            WatchPassKind::StaticVerify.prevention_layer(),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(WatchPassKind::DstSweep.prevention_layer(), PreventionLayer::Evaluation);

        assert!(WatchPassOutcome::Passed.is_passed());
        assert!(!WatchPassOutcome::Failed.is_passed());
        assert!(WatchPassOutcome::Passed.emits_signal());
        assert!(!WatchPassOutcome::Preempted.emits_signal());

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

        Some(())
    })();
    assert_eq!(checked, Some(()));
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
        assert!(parse_signal_log_path("/tmp/signals.jsonl".to_owned()).is_ok());
        assert!(parse_signal_log_path(String::new()).is_err());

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
        let mut seq_max = i64::MAX as u64;
        let k = WatchPassKind::StaticVerify;
        assert!(
            emit_signal_record_from_parts(
                &log_file,
                &mut seq_max,
                &oid,
                k,
                ClaimStatus::Observed,
                "ok".to_owned(),
                vec![]
            )
            .is_err()
        );
        let mut seq0 = 0u64;
        assert!(
            emit_signal_record_from_parts(
                &log_file,
                &mut seq0,
                &oid,
                k,
                ClaimStatus::Observed,
                String::new(),
                vec![]
            )
            .is_err()
        );
        assert!(
            emit_signal_record_from_parts(
                &log_file,
                &mut seq0,
                &oid,
                k,
                ClaimStatus::Observed,
                "ok".to_owned(),
                vec![e1, e1]
            )
            .is_err()
        );
        assert!(
            emit_signal_record_from_parts(
                &log_file,
                &mut seq0,
                &oid,
                k,
                ClaimStatus::Accepted,
                "ok".to_owned(),
                vec![]
            )
            .is_err()
        );
        assert!(
            emit_signal_record_from_parts(
                Path::new(""),
                &mut seq0,
                &oid,
                k,
                ClaimStatus::Observed,
                "ok".to_owned(),
                vec![]
            )
            .is_err()
        );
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
        );
        let decoded: SignalLogRecord = serde_json::from_str(&encoded).ok()?;
        assert_eq!(decoded.event_id, e1);
        assert_eq!(decoded.event, event);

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
                |_, _| Err(AppError::Io { operation: "write", detail: "fail".to_owned() }),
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

        let valid_jsonl = include_str!("../fixtures/watch_signal_log_v1.jsonl");
        let (records, log) = parse_and_replay_signal_log(&format!("\n{valid_jsonl}\n")).ok()?;
        assert_eq!(records.len(), 2);
        assert_eq!(log.len(), 2);

        let bad_version = valid_jsonl.replacen("\"format_version\":1", "\"format_version\":2", 1);
        assert!(parse_and_replay_signal_log(&bad_version).is_err());
        let zero_version = valid_jsonl.replacen("\"format_version\":1", "\"format_version\":0", 1);
        assert!(parse_and_replay_signal_log(&zero_version).is_err());
        let first_line = valid_jsonl.lines().next()?;
        assert!(parse_and_replay_signal_log(&format!("{first_line}\n{first_line}\n")).is_err());
        assert!(load_signal_log(&dir).is_err());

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

        // Pre-seed one signal from a foreign producer (producer=1) so producer filter hits false.
        let foreign_line = include_str!("../fixtures/watch_signal_log_v1.jsonl")
            .lines()
            .next()?
            .replacen("\"producer\":7", "\"producer\":1", 1);
        fs::write(scratch.join("babl-f-signals.jsonl"), format!("{foreign_line}\n")).ok()?;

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
        assert_eq!(report.passes[0].outcome, WatchPassOutcome::Failed);
        assert_eq!(report.passes[1].outcome, WatchPassOutcome::Preempted);
        assert_eq!(report.passes[2].outcome, WatchPassOutcome::Failed);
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
        assert_eq!(rep.passes[1].outcome, WatchPassOutcome::Failed);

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
        assert!(
            execute_watch_with_ports(&base_opts, &mut r0, &clock, &bad_temp, &drain, &interrupt)
                .is_err()
        );
        let long_scratch = WatchScratchDir::try_new("a".repeat(4090)).ok()?;
        let opts_long_log = make_watch_options(Some(long_scratch), None)?;
        assert!(
            execute_watch_with_ports(&opts_long_log, &mut r0, &clock, &temp_id, &drain, &interrupt)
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
            Err(AppError::Io { .. })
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
            Err(AppError::Io { .. })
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
        let opts = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            None,
        )?;
        let mut r_io = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_io.push_step(ScriptedStep::IoErr("git missing"));
        assert!(
            execute_watch_with_ports(&opts, &mut r_io, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_exit = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_exit.push_fail(128, "unknown revision");
        assert!(
            execute_watch_with_ports(&opts, &mut r_exit, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_bad_oid = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_bad_oid.push_ok("not-a-hex-oid");
        assert!(
            execute_watch_with_ports(&opts, &mut r_bad_oid, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_wt_fail = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_wt_fail.push_ok(&format!("{OID_A}\n"));
        r_wt_fail.push_fail(128, "worktree add failed");
        r_wt_fail.push_ok("");
        r_wt_fail.push_ok("");
        assert!(
            execute_watch_with_ports(&opts, &mut r_wt_fail, &clock, &temp_id, &drain, &interrupt)
                .is_err()
        );

        let mut r_mid_fail = ScriptedWatchRunner::new(Arc::clone(&clock));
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
            super::pin_detached_worktree(&mut r_pin, &repo, &scratch, &oid, &pinned_temp, t10)
                .is_err()
        );
        let wt_too_long = PathBuf::from("a".repeat(4070));
        assert!(
            super::pin_detached_worktree(&mut r_pin, &repo, &wt_too_long, &oid, &pinned_temp, t10)
                .is_err()
        );
        let target_too_long = PathBuf::from("a".repeat(4060));
        assert!(
            super::pin_detached_worktree(
                &mut r_pin,
                &repo,
                &target_too_long,
                &oid,
                &pinned_temp,
                t10
            )
            .is_err()
        );

        // 2) Signal log parent is a regular file -> append_signal_record fails mid-pass
        let file_blocker = dir.join("not-a-dir");
        fs::write(&file_blocker, "x").ok()?;
        let opts_bad_log = make_watch_options(
            Some(WatchScratchDir::try_new(scratch.to_string_lossy().into_owned()).ok()?),
            Some(
                SignalLogPath::try_new(file_blocker.join("s.jsonl").to_string_lossy().into_owned())
                    .ok()?,
            ),
        )?;
        let mut r_log = ScriptedWatchRunner::new(Arc::clone(&clock));
        r_log.push_ok(&format!("{OID_A}\n"));
        r_log.push_worktree_add_ok();
        r_log.push_ok("verify ok");
        r_log.push_ok("");
        r_log.push_ok("");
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
