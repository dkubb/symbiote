use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestVerdict, BurndownGateStatus, BurndownMode,
    CandidateDetectorKind, CandidateSpec, CausalParents, ClaimStatus, FormatVersion, GitOid,
    HumanRulingPayload, HumanVerdict, LinkedTags, MAX_FOOTPRINT_BYTES, MAX_FOOTPRINT_LINES,
    MAX_FOOTPRINT_RUNTIME_MS, PreventionLayer, ProposalPayload, RationaleText, RuleId, SignalBody,
    SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
    build_backtest_signal_event,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_runtime::{
    ClockPort, ManualClock, ManualTempIdPort, MonotonicInstant, encode_babl_signal_record,
};

use symbiote_babl_runner::babl_f::{BABLF_BACKTEST_PRODUCER_ID, ProducerHeads};
use symbiote_babl_runner::backtest::{
    BACKTEST_SCRATCH_ROOT_DIR_NAME, BACKTEST_TARGET_PREFIX, BablFBacktestOptions,
    BacktestEvaluation, BacktestPrograms, BacktestRuntimeBins, BurndownReport,
    ClassifiedDetectorRun, DEFAULT_BACKTEST_PLAN_FILE, DEFAULT_BACKTEST_TIMEOUT_SECS,
    DetectorRunOutcome, DraftBranchName, admit_and_encode_backtest_event, autofix_command_spec,
    build_backtest_event_from_summary, build_maintenance_footprint, clamp_finding_count,
    classify_detector_outcome, classify_detector_run, decide_backtest_evaluation,
    default_autofix_tool_for, derive_burndown_task_id, derive_default_rule_id_with_prefix,
    detector_command_spec, evaluate_commit_in_detached_worktree,
    execute_babl_f_backtest_with_ports, execute_babl_f_backtest_with_programs,
    execute_draft_branch_burndown, measure_candidate_spec_footprint, parse_autofix_tool_kind_arg,
    parse_backtest_repo_path, parse_backtest_rule_id, parse_backtest_summary,
    parse_backtest_working_dir, parse_burndown_mode_arg, parse_candidate_detector_kind_arg,
    parse_porcelain_changed_files, prepare_isolated_target_dir,
};
use symbiote_babl_runner::review::SignalLogPath;
use symbiote_babl_runner::types::{OutputFormat, PlanPath};
use symbiote_babl_runner::watch::{CommonGitDir, WatchRepoPath, WatchScratchDir};

const FIX_OID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT_OID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(label: &str) -> PathBuf {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("sym-bt-unit-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

enum ScriptStep {
    Run(Result<ProcessOutput, ProcessError>),
    Env(Result<Option<ProcessOutput>, ProcessFailure>),
}

struct ScriptedRunner {
    steps: VecDeque<ScriptStep>,
    recorded: Vec<CommandSpec>,
    clock_step_ms: u64,
    clock: ManualClock,
}

impl ScriptedRunner {
    fn new(steps: Vec<ScriptStep>) -> Self {
        Self {
            steps: steps.into(),
            recorded: Vec::new(),
            clock_step_ms: 25,
            clock: ManualClock::new(),
        }
    }

    fn ok_out(stdout: &str) -> ScriptStep {
        ScriptStep::Run(Ok(ProcessOutput::new(ProcessExit::SUCCESS, stdout, "")))
    }

    fn err_out(code: u8, stdout: &str, stderr: &str) -> ScriptStep {
        let exit = ProcessExit::Exited(ExitCode::new(code));
        ScriptStep::Run(Ok(ProcessOutput::new(exit, stdout, stderr)))
    }

    fn env_out(code: u8, stdout: &str, stderr: &str) -> ScriptStep {
        let exit = ProcessExit::Exited(ExitCode::new(code));
        ScriptStep::Env(Ok(Some(ProcessOutput::new(exit, stdout, stderr))))
    }

    fn env_signaled(stderr: &str) -> ScriptStep {
        ScriptStep::Env(Ok(Some(ProcessOutput::new(ProcessExit::Signaled, "", stderr))))
    }

    fn clippy_hit() -> ScriptStep {
        Self::env_out(
            101,
            concat!(
                r#"{"reason":"compiler-message","message":{"level":"error","message":"used unwrap","code":{"code":"clippy::unwrap_used"},"rendered":"src/lib.rs:1: error: clippy::unwrap_used\n"}}"#,
                "\n"
            ),
            "",
        )
    }
}

impl ProcessRunner for ScriptedRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.recorded.push(spec.clone());
        match self.steps.pop_front() {
            Some(ScriptStep::Run(res)) => res,
            _ => Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", "")),
        }
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        _timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.run(spec)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.recorded.push(spec.clone());
        let _ = self.clock.advance_millis(self.clock_step_ms);
        match self.steps.pop_front() {
            Some(ScriptStep::Env(res)) => res,
            _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
        }
    }
}

struct StepClock {
    step_ms: u64,
    ticks: AtomicU64,
}

impl StepClock {
    const fn new(step_ms: u64) -> Self {
        Self { step_ms, ticks: AtomicU64::new(0) }
    }
}

impl ClockPort for StepClock {
    fn now(&self) -> MonotonicInstant {
        let idx = self.ticks.fetch_add(1, Ordering::Relaxed);
        MonotonicInstant::from_millis(idx.saturating_mul(self.step_ms))
    }

    fn sleep(&self, _duration: std::time::Duration) {}
}

fn write_overflow_log(path: &std::path::Path) -> Result<(), String> {
    let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
    let rule_id = RuleId::try_new("rule:max".to_owned()).map_err(|e| e.to_string())?;
    let max_id = EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, i64::MAX as u64)
        .map_err(|e| format!("{e:?}"))?;
    let ev = build_backtest_signal_event(symbiote_babl::BacktestEventParams {
        fix_commit: oid,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id,
        stratum: WorkStratum::L2,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        summary: SignalSummary::try_new("ToolCandidateBacktested".to_owned())
            .map_err(|e| e.to_string())?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
    });
    let mut log = SignalLog::with_defaults();
    let acc = log.admit(max_id, ev).map_err(|e| format!("{e:?}"))?;
    fs::write(path, format!("{}\n", encode_babl_signal_record(&acc))).map_err(|e| e.to_string())
}

fn write_ratified_log(path: &std::path::Path, rule_name: &str) -> Result<(), String> {
    let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
    let rule_id = RuleId::try_new(rule_name.to_owned()).map_err(|e| e.to_string())?;
    let prop_id = EventId::try_new(13, 1).map_err(|e| format!("{e:?}"))?;
    let ruling_id = EventId::try_new(14, 1).map_err(|e| format!("{e:?}"))?;

    let prop_payload = ProposalPayload::try_new(
        rule_id,
        PreventionLayer::DeterministicTool,
        None,
        SignalSummary::try_new("ban unwrap".to_owned()).map_err(|e| e.to_string())?,
        RationaleText::try_new("prevent panics".to_owned()).map_err(|e| e.to_string())?,
        None,
    )
    .map_err(|e| e.to_string())?;
    let prop_ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::StaticVerify,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Proposed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Proposal(prop_payload),
    })
    .map_err(|e| e.to_string())?;
    let ruling_ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: oid,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![prop_id]).map_err(|e| e.to_string())?,
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            rationale: RationaleText::try_new("ratified".to_owned()).map_err(|e| e.to_string())?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| e.to_string())?;

    let mut log = SignalLog::with_defaults();
    let acc_p = log.admit(prop_id, prop_ev).map_err(|e| format!("{e:?}"))?;
    let acc_r = log.admit(ruling_id, ruling_ev).map_err(|e| format!("{e:?}"))?;
    let content =
        format!("{}\n{}\n", encode_babl_signal_record(&acc_p), encode_babl_signal_record(&acc_r));
    fs::write(path, content).map_err(|e| e.to_string())
}

fn base_opts(dir: &std::path::Path) -> Result<BablFBacktestOptions, String> {
    Ok(BablFBacktestOptions {
        fix_commit: GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?,
        candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned())
            .map_err(|e| e.to_string())?,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id: None,
        repo_path: WatchRepoPath::try_new(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
        scratch_dir: Some(
            WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        ),
        signal_log: Some(
            SignalLogPath::try_new(dir.join("signals.jsonl").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        ),
        timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
        stratum: WorkStratum::L2,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        burndown_mode: BurndownMode::Disabled,
        plan_file: None,
        draft_branch: None,
        autofix_tool: None,
        format: OutputFormat::Json,
    })
}

#[test]
fn parsers_builders_and_footprint_helpers_cover_valid_and_error_paths() -> Result<(), String> {
    assert_eq!(
        parse_candidate_detector_kind_arg("clippy-config"),
        Ok(CandidateDetectorKind::ClippyConfig)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("clippy_config"),
        Ok(CandidateDetectorKind::ClippyConfig)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("ast-grep-rule"),
        Ok(CandidateDetectorKind::AstGrepRule)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("ast_grep_rule"),
        Ok(CandidateDetectorKind::AstGrepRule)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("xtask-verify-check"),
        Ok(CandidateDetectorKind::XtaskVerifyCheck)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("xtask_verify_check"),
        Ok(CandidateDetectorKind::XtaskVerifyCheck)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("generator-improvement"),
        Ok(CandidateDetectorKind::GeneratorImprovement)
    );
    assert_eq!(
        parse_candidate_detector_kind_arg("generator_improvement"),
        Ok(CandidateDetectorKind::GeneratorImprovement)
    );
    assert!(parse_candidate_detector_kind_arg("bad").is_err());

    assert_eq!(parse_autofix_tool_kind_arg("clippy-fix"), Ok(AutofixToolKind::ClippyFix));
    assert_eq!(parse_autofix_tool_kind_arg("clippy_fix"), Ok(AutofixToolKind::ClippyFix));
    assert_eq!(
        parse_autofix_tool_kind_arg("ast-grep-rewrite"),
        Ok(AutofixToolKind::AstGrepRewrite)
    );
    assert_eq!(
        parse_autofix_tool_kind_arg("ast_grep_rewrite"),
        Ok(AutofixToolKind::AstGrepRewrite)
    );
    assert!(parse_autofix_tool_kind_arg("bad").is_err());

    assert_eq!(parse_burndown_mode_arg("disabled"), Ok(BurndownMode::Disabled));
    assert_eq!(parse_burndown_mode_arg("queue-plan-task"), Ok(BurndownMode::QueuePlanTask));
    assert_eq!(parse_burndown_mode_arg("queue_plan_task"), Ok(BurndownMode::QueuePlanTask));
    assert_eq!(parse_burndown_mode_arg("draft-branch"), Ok(BurndownMode::DraftBranch));
    assert_eq!(parse_burndown_mode_arg("draft_branch"), Ok(BurndownMode::DraftBranch));
    assert!(parse_burndown_mode_arg("bad").is_err());

    let db = DraftBranchName::try_new("  draft/fix  ".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(db.as_str(), "draft/fix");
    assert_eq!(DraftBranchName::from_str("draft/fix").ok(), Some(db));
    assert!(DraftBranchName::try_new("   ".to_owned()).is_err());
    assert!(DraftBranchName::try_new("a".repeat(257)).is_err());
    assert!(DraftBranchName::try_new("a\nb".to_owned()).is_err());
    assert!(DraftBranchName::from_str("").is_err());
    Ok(())
}

#[test]
fn programs_parsers_and_rule_derivation_cover_valid_and_error_paths() -> Result<(), String> {
    assert!(BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).is_ok());
    assert!(
        BacktestPrograms::try_new(BacktestRuntimeBins {
            cargo: "",
            ..BacktestRuntimeBins::DEFAULT
        })
        .is_err()
    );
    assert!(
        BacktestPrograms::try_new(BacktestRuntimeBins {
            ast_grep: "",
            ..BacktestRuntimeBins::DEFAULT
        })
        .is_err()
    );
    assert!(
        BacktestPrograms::try_new(BacktestRuntimeBins {
            dag_chart: "",
            ..BacktestRuntimeBins::DEFAULT
        })
        .is_err()
    );
    assert!(parse_backtest_working_dir(String::new()).is_err());
    assert!(parse_backtest_repo_path(String::new()).is_err());
    assert!(parse_backtest_rule_id(String::new()).is_err());
    assert!(parse_backtest_summary(String::new()).is_err());
    assert_eq!(clamp_finding_count(3), 3);
    assert_eq!(clamp_finding_count(usize::MAX), u32::MAX);

    assert_eq!(
        default_autofix_tool_for(CandidateDetectorKind::AstGrepRule),
        AutofixToolKind::AstGrepRewrite
    );
    assert_eq!(
        default_autofix_tool_for(CandidateDetectorKind::ClippyConfig),
        AutofixToolKind::ClippyFix
    );
    assert_eq!(
        default_autofix_tool_for(CandidateDetectorKind::XtaskVerifyCheck),
        AutofixToolKind::ClippyFix
    );
    assert_eq!(
        default_autofix_tool_for(CandidateDetectorKind::GeneratorImprovement),
        AutofixToolKind::ClippyFix
    );

    let sym_only = CandidateSpec::try_new("---".to_owned()).map_err(|e| e.to_string())?;
    let derived_fallback = derive_default_rule_id_with_prefix(
        "backtest",
        CandidateDetectorKind::ClippyConfig,
        &sym_only,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(derived_fallback.as_str(), "backtest:clippy_config:candidate");
    let trailing = CandidateSpec::try_new("foo---".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(
        derive_default_rule_id_with_prefix(
            "backtest",
            CandidateDetectorKind::ClippyConfig,
            &trailing
        )
        .map_err(|e| e.to_string())?
        .as_str(),
        "backtest:clippy_config:foo"
    );
    let long_spec = CandidateSpec::try_new("a".repeat(120)).map_err(|e| e.to_string())?;
    let derived_long = derive_default_rule_id_with_prefix(
        "backtest",
        CandidateDetectorKind::ClippyConfig,
        &long_spec,
    )
    .map_err(|e| e.to_string())?;
    assert!(derived_long.as_str().starts_with("backtest:clippy_config:"));
    assert_eq!(
        derive_burndown_task_id(&derived_fallback),
        "T-BURNDOWN-BACKTEST-CLIPPY-CONFIG-CANDIDATE"
    );
    Ok(())
}

#[test]
fn footprint_findings_witness_and_porcelain_helpers_cover_all_branches() -> Result<(), String> {
    let dir = fresh_dir("helpers");
    let rule_file = dir.join("rule.yml");
    fs::write(&rule_file, "id: test\nlanguage: rust\n").map_err(|e| e.to_string())?;
    let bin_file = dir.join("binary.rule");
    fs::write(&bin_file, [0xffu8, 0xfeu8]).map_err(|e| e.to_string())?;
    let repo =
        WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).map_err(|e| e.to_string())?;
    let direct_spec = CandidateSpec::try_new(rule_file.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    assert_eq!(measure_candidate_spec_footprint(&repo, &direct_spec), (2, 24));
    let bin_spec = CandidateSpec::try_new("binary.rule".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(measure_candidate_spec_footprint(&repo, &bin_spec), (1, 11));
    let rel_spec = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(measure_candidate_spec_footprint(&repo, &rel_spec), (2, 24));
    let inline_spec =
        CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(measure_candidate_spec_footprint(&repo, &inline_spec), (1, 19));

    assert!(build_maintenance_footprint(1, 10, 5, 6, CandidateDetectorKind::ClippyConfig).is_ok());
    assert!(
        build_maintenance_footprint(usize::MAX, 1, 0, 0, CandidateDetectorKind::ClippyConfig)
            .is_err()
    );
    assert!(
        build_maintenance_footprint(1, usize::MAX, 0, 0, CandidateDetectorKind::ClippyConfig)
            .is_err()
    );
    assert!(
        build_maintenance_footprint(1, 1, u64::MAX, 0, CandidateDetectorKind::ClippyConfig)
            .is_err()
    );
    assert!(
        build_maintenance_footprint(1, 1, 0, u64::MAX, CandidateDetectorKind::ClippyConfig)
            .is_err()
    );
    assert!(
        build_maintenance_footprint(
            (MAX_FOOTPRINT_LINES + 1) as usize,
            1,
            0,
            0,
            CandidateDetectorKind::ClippyConfig
        )
        .is_err()
    );
    assert!(
        build_maintenance_footprint(
            1,
            (MAX_FOOTPRINT_BYTES + 1) as usize,
            0,
            0,
            CandidateDetectorKind::ClippyConfig
        )
        .is_err()
    );
    assert!(
        build_maintenance_footprint(
            1,
            1,
            u64::from(MAX_FOOTPRINT_RUNTIME_MS) + 1,
            0,
            CandidateDetectorKind::ClippyConfig
        )
        .is_err()
    );
    assert!(
        build_maintenance_footprint(
            1,
            1,
            0,
            u64::from(MAX_FOOTPRINT_RUNTIME_MS) + 1,
            CandidateDetectorKind::ClippyConfig
        )
        .is_err()
    );

    assert_eq!(
        parse_porcelain_changed_files(" M src/lib.rs\r\n?? a.rs\nab\nM   \n"),
        vec!["src/lib.rs".to_owned(), "a.rs".to_owned()]
    );
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn command_specs_admit_and_burndown_report_cover_all_branches() -> Result<(), String> {
    let dir = fresh_dir("specs");
    let inline_spec =
        CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;

    let programs =
        BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
    let wd = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    let short_rule = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
    let long_rule = CandidateSpec::try_new("rule.yaml".to_owned()).map_err(|e| e.to_string())?;
    let pat = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
    let ver = CandidateSpec::try_new("verify".to_owned()).map_err(|e| e.to_string())?;
    let chk = CandidateSpec::try_new("glossary".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(
        detector_command_spec(
            CandidateDetectorKind::ClippyConfig,
            &inline_spec,
            wd.clone(),
            &programs
        )
        .program
        .as_str(),
        "cargo"
    );
    assert_eq!(
        detector_command_spec(
            CandidateDetectorKind::AstGrepRule,
            &short_rule,
            wd.clone(),
            &programs
        )
        .args
        .as_slice()[0],
        "scan"
    );
    assert_eq!(
        detector_command_spec(
            CandidateDetectorKind::AstGrepRule,
            &long_rule,
            wd.clone(),
            &programs
        )
        .args
        .as_slice()[0],
        "scan"
    );
    assert_eq!(
        detector_command_spec(CandidateDetectorKind::AstGrepRule, &pat, wd.clone(), &programs)
            .args
            .as_slice()[0],
        "run"
    );
    assert_eq!(
        detector_command_spec(CandidateDetectorKind::XtaskVerifyCheck, &ver, wd.clone(), &programs)
            .args
            .as_slice()
            .len(),
        2
    );
    assert_eq!(
        detector_command_spec(CandidateDetectorKind::XtaskVerifyCheck, &chk, wd.clone(), &programs)
            .args
            .as_slice()
            .len(),
        4
    );
    assert_eq!(
        detector_command_spec(
            CandidateDetectorKind::GeneratorImprovement,
            &chk,
            wd.clone(),
            &programs
        )
        .args
        .as_slice()[0],
        "test"
    );
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn autofix_command_spec_covers_all_tools_and_rule_formats() -> Result<(), String> {
    let dir = fresh_dir("autofix-specs");
    let programs =
        BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
    let wd = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    let inline_spec =
        CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;
    let short_rule = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
    let long_rule = CandidateSpec::try_new("rule.yaml".to_owned()).map_err(|e| e.to_string())?;
    let pat = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(
        autofix_command_spec(AutofixToolKind::ClippyFix, &inline_spec, wd.clone(), &programs)
            .program
            .as_str(),
        "cargo"
    );
    assert_eq!(
        autofix_command_spec(AutofixToolKind::AstGrepRewrite, &short_rule, wd.clone(), &programs)
            .args
            .as_slice()[0],
        "scan"
    );
    assert_eq!(
        autofix_command_spec(AutofixToolKind::AstGrepRewrite, &long_rule, wd.clone(), &programs)
            .args
            .as_slice()[0],
        "scan"
    );
    assert_eq!(
        autofix_command_spec(AutofixToolKind::AstGrepRewrite, &pat, wd, &programs).args.as_slice()
            [0],
        "run"
    );
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn admit_overflow_and_burndown_report_serde_round_trip() -> Result<(), String> {
    let derived_fallback = RuleId::try_new("backtest:clippy_config:candidate".to_owned())
        .map_err(|e| e.to_string())?;
    let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
    let ev = build_backtest_signal_event(symbiote_babl::BacktestEventParams {
        fix_commit: oid,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id: derived_fallback,
        stratum: WorkStratum::L2,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        summary: SignalSummary::try_new("ToolCandidateBacktested".to_owned())
            .map_err(|e| e.to_string())?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
    });
    let mut tiny_log =
        SignalLog::new(EventCapacity::const_new::<1>(), EventCapacity::const_new::<1>());
    let mut heads = ProducerHeads::new();
    assert!(admit_and_encode_backtest_event(&mut tiny_log, &mut heads, ev.clone()).is_ok());
    assert!(admit_and_encode_backtest_event(&mut tiny_log, &mut heads, ev.clone()).is_err());
    let _ = heads.insert(
        BABLF_BACKTEST_PRODUCER_ID,
        (u64::MAX, EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, 1).map_err(|e| format!("{e:?}"))?),
    );
    assert!(admit_and_encode_backtest_event(&mut tiny_log, &mut heads, ev).is_err());

    let rep = BurndownReport {
        mode: BurndownMode::Disabled,
        gate_status: BurndownGateStatus::Disabled,
        autofix_tool: None,
        plan_file: None,
        queued_task_id: None,
        draft_branch: None,
        changed_files: Vec::new(),
    };
    let rep_json = serde_json::to_string(&rep).map_err(|e| e.to_string())?;
    assert_eq!(serde_json::from_str::<BurndownReport>(&rep_json).map_err(|e| e.to_string())?, rep);
    Ok(())
}

#[test]
fn execute_backtest_covers_happy_paths_burndown_and_failure_cleanup() -> Result<(), String> {
    let dir = fresh_dir("exec");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(7).ok_or("nz")?);

    // 1. Happy path Disabled with default scratch_dir (None) and derived rule_id
    let mut opts = base_opts(&dir)?;
    opts.scratch_dir = None;
    let mut runner = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(".git\n"), // common git dir for default scratch isolation
        ScriptedRunner::ok_out(""),       // pre worktree add
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""), // pre worktree remove
        ScriptedRunner::ok_out(""), // pre worktree prune
        ScriptedRunner::ok_out(""), // post worktree add
        ScriptedRunner::env_out(0, "ok", ""),
        ScriptedRunner::ok_out(""), // post worktree remove
        ScriptedRunner::ok_out(""), // post worktree prune
    ]);
    let out = execute_babl_f_backtest_with_ports(&opts, &mut runner, &clock, &temp_id)
        .map_err(|e| e.to_string())?;
    assert_eq!(out.verdict, BacktestVerdict::CleanCatch);
    assert_eq!(out.cleaned_worktrees, 2);
    assert_eq!(out.burndown.gate_status, BurndownGateStatus::Disabled);
    let expected_common = CommonGitDir::try_new(dir.join(".git").to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    let expected_sc = expected_common
        .default_scratch_dir_under(&dir, BACKTEST_SCRATCH_ROOT_DIR_NAME)
        .map_err(|e| e.to_string())?;
    assert!(std::path::Path::new(expected_sc.as_str()).is_dir());

    // 2. Ratified QueuePlanTask (default plan_file and explicit plan_file)
    let log_path = dir.join("ratified.jsonl");
    write_ratified_log(&log_path, "rule:unwrap")?;
    let mut q_opts = base_opts(&dir)?;
    q_opts.signal_log = Some(
        SignalLogPath::try_new(log_path.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    q_opts.rule_id = Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
    q_opts.burndown_mode = BurndownMode::QueuePlanTask;
    q_opts.plan_file =
        Some(PlanPath::try_new(DEFAULT_BACKTEST_PLAN_FILE.to_owned()).map_err(|e| e.to_string())?);
    let mut q_runner = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::env_out(0, "", ""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out("queued"), // dag-chart
    ]);
    let q_out = execute_babl_f_backtest_with_ports(&q_opts, &mut q_runner, &clock, &temp_id)
        .map_err(|e| e.to_string())?;
    assert_eq!(q_out.burndown.gate_status, BurndownGateStatus::Permitted);
    assert_eq!(q_out.burndown.queued_task_id.as_deref(), Some("T-BURNDOWN-RULE-UNWRAP"));

    // 3. Ratified DraftBranch with changed files AND without changed files
    for porcelain in [" M src/lib.rs\n", ""] {
        let mut d_opts = q_opts.clone();
        d_opts.burndown_mode = BurndownMode::DraftBranch;
        d_opts.plan_file = None;
        d_opts.draft_branch =
            Some(DraftBranchName::try_new("draft/unwrap".to_owned()).map_err(|e| e.to_string())?);
        let mut steps = vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""), // draft worktree add -b
            ScriptedRunner::env_out(0, "fixed", ""), // autofix
            ScriptedRunner::ok_out(porcelain), // git status --porcelain
        ];
        if !porcelain.is_empty() {
            steps.push(ScriptedRunner::ok_out("")); // git add
            steps.push(ScriptedRunner::ok_out("")); // git commit
        }
        steps.push(ScriptedRunner::ok_out("")); // remove
        steps.push(ScriptedRunner::ok_out("")); // prune
        let mut d_runner = ScriptedRunner::new(steps);
        let d_out = execute_babl_f_backtest_with_ports(&d_opts, &mut d_runner, &clock, &temp_id)
            .map_err(|e| e.to_string())?;
        assert_eq!(d_out.cleaned_worktrees, 3);
        assert_eq!(d_out.burndown.changed_files.is_empty(), porcelain.is_empty());
    }

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn execute_backtest_fails_closed_on_all_error_paths() -> Result<(), String> {
    let dir = fresh_dir("errors");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(8).ok_or("nz")?);

    // Unreadable signal log (directory) & corrupt signal log
    let mut bad_log_opts = base_opts(&dir)?;
    bad_log_opts.signal_log = Some(
        SignalLogPath::try_new(dir.to_string_lossy().into_owned()).map_err(|e| e.to_string())?,
    );
    let mut r0 = ScriptedRunner::new(Vec::new());
    assert!(execute_babl_f_backtest_with_ports(&bad_log_opts, &mut r0, &clock, &temp_id).is_err());

    let corrupt_file = dir.join("corrupt.jsonl");
    fs::write(&corrupt_file, "{bad json}\n").map_err(|e| e.to_string())?;
    bad_log_opts.signal_log = Some(
        SignalLogPath::try_new(corrupt_file.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    assert!(execute_babl_f_backtest_with_ports(&bad_log_opts, &mut r0, &clock, &temp_id).is_err());

    // Unratified burn-down refused fail-closed before running git
    let mut unrat = base_opts(&dir)?;
    unrat.burndown_mode = BurndownMode::QueuePlanTask;
    assert!(execute_babl_f_backtest_with_ports(&unrat, &mut r0, &clock, &temp_id).is_err());
    assert_eq!(r0.recorded.len(), 0);

    // Ratified rule targeting protected branch `main` refused fail-closed
    let log_path = dir.join("ratified.jsonl");
    write_ratified_log(&log_path, "rule:unwrap")?;
    let mut prot = base_opts(&dir)?;
    prot.signal_log = Some(
        SignalLogPath::try_new(log_path.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    prot.rule_id = Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
    prot.burndown_mode = BurndownMode::DraftBranch;
    prot.draft_branch =
        Some(DraftBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?);
    assert!(execute_babl_f_backtest_with_ports(&prot, &mut r0, &clock, &temp_id).is_err());

    // Invalid programs & invalid default rule prefix
    let opts = base_opts(&dir)?;
    assert!(
        execute_babl_f_backtest_with_programs(
            &opts,
            &mut r0,
            &clock,
            &temp_id,
            BacktestRuntimeBins { cargo: "", ..BacktestRuntimeBins::DEFAULT }
        )
        .is_err()
    );
    assert!(
        execute_babl_f_backtest_with_programs(
            &opts,
            &mut r0,
            &clock,
            &temp_id,
            BacktestRuntimeBins { rule_prefix: "bad\nprefix", ..BacktestRuntimeBins::DEFAULT }
        )
        .is_err()
    );
    let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
    assert!(build_backtest_event_from_summary(&opts, &rid, true, 0, String::new()).is_err());

    // Bad parent OID & git rev-parse non-zero exit
    let mut r_oid = ScriptedRunner::new(vec![ScriptedRunner::ok_out("not-an-oid")]);
    assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_oid, &clock, &temp_id).is_err());
    let mut r_rev_fail = ScriptedRunner::new(vec![ScriptedRunner::err_out(128, "", "unknown rev")]);
    assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_rev_fail, &clock, &temp_id).is_err());

    // Uncreatable scratch_dir (blocked by regular file)
    let blocker = dir.join("file-blocker");
    fs::write(&blocker, "x").map_err(|e| e.to_string())?;
    let mut bad_scratch = base_opts(&dir)?;
    bad_scratch.scratch_dir = Some(
        WatchScratchDir::try_new(blocker.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    let mut r_sc = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
    assert!(execute_babl_f_backtest_with_ports(&bad_scratch, &mut r_sc, &clock, &temp_id).is_err());

    // Pre-fix worktree add failure, runner ProcessFailure, runner Ok(None), post-fix failure
    let failure_scripts = vec![
        vec![ScriptedRunner::ok_out(PARENT_OID), ScriptedRunner::err_out(128, "", "wt add fail")],
        vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed(
                "boom".to_owned(),
            )))),
        ],
        vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptStep::Env(Ok(None)),
        ],
        vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(128, "", "post wt add fail"),
        ],
    ];
    for script in failure_scripts {
        let mut r = ScriptedRunner::new(script);
        assert!(execute_babl_f_backtest_with_ports(&opts, &mut r, &clock, &temp_id).is_err());
    }
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn execute_backtest_fails_closed_on_path_runtime_overflow_and_append_errors() -> Result<(), String>
{
    let dir = fresh_dir("path-and-append-errors");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(8).ok_or("nz")?);
    let opts = base_opts(&dir)?;
    let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
    let mut r0 = ScriptedRunner::new(Vec::new());

    // Oversized scratch path for target_dir, detached worktree, and draft branch worktree
    let huge_scratch = PathBuf::from("a".repeat(4080));
    let programs =
        BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
    let valid_td = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    let mut cleaned = 0u32;
    assert!(prepare_isolated_target_dir(&huge_scratch, &opts.fix_commit, &temp_id).is_err());
    assert!(
        evaluate_commit_in_detached_worktree(
            &mut r0,
            &clock,
            &temp_id,
            &programs,
            &opts.repo_path,
            &huge_scratch,
            &valid_td,
            "pre",
            &opts.fix_commit,
            opts.detector_kind,
            &opts.candidate,
            opts.timeout_secs,
            &mut cleaned,
        )
        .is_err()
    );
    assert!(
        execute_draft_branch_burndown(
            &mut r0,
            &clock,
            &temp_id,
            &programs,
            &opts,
            &rid,
            &huge_scratch,
            &valid_td,
            "draft/long",
            &mut cleaned,
        )
        .is_err()
    );

    // Regular file blocker at exact isolated target_path
    let blocker_scratch = dir.join("target-block-scratch");
    fs::create_dir_all(&blocker_scratch).map_err(|e| e.to_string())?;
    let target_tid = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(10).ok_or("nz")?);
    let exact_target =
        blocker_scratch.join(format!("{BACKTEST_TARGET_PREFIX}{}-10-1", &FIX_OID[..12]));
    fs::write(&exact_target, "blocker").map_err(|e| e.to_string())?;
    let mut blk_opts = base_opts(&dir)?;
    blk_opts.scratch_dir = Some(
        WatchScratchDir::try_new(blocker_scratch.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    let mut r_blk = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
    assert!(
        execute_babl_f_backtest_with_ports(&blk_opts, &mut r_blk, &clock, &target_tid).is_err()
    );

    // Footprint runtime overflow inside run_pre_and_post_backtest
    let slow_clock = StepClock::new(u64::from(MAX_FOOTPRINT_RUNTIME_MS) + 1);
    let mut r_slow = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::env_out(0, "", ""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
    ]);
    assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_slow, &slow_clock, &temp_id).is_err());
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn execute_backtest_fails_closed_on_admit_overflow_and_unwritable_log() -> Result<(), String> {
    let dir = fresh_dir("admit-and-append-errors");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(11).ok_or("nz")?);

    // Producer sequence overflow during admit_and_encode_backtest_event
    let overflow_log = dir.join("overflow.jsonl");
    write_overflow_log(&overflow_log)?;
    let mut ov_opts = base_opts(&dir)?;
    ov_opts.signal_log = Some(
        SignalLogPath::try_new(overflow_log.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    let mut r_ov = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::env_out(0, "", ""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
    ]);
    assert!(execute_babl_f_backtest_with_ports(&ov_opts, &mut r_ov, &clock, &temp_id).is_err());

    // Exclusively locked signal log passes read-only load and fails append_line_durably
    let locked_log = dir.join("locked-signals.jsonl");
    fs::write(&locked_log, "").map_err(|e| e.to_string())?;
    let lock_handle = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(&locked_log)
        .map_err(|e| e.to_string())?;
    let held_lock = symbiote_babl_runner::lock_exclusive_file(lock_handle, "hold backtest log")
        .map_err(|e| e.to_string())?;
    let mut unwritable_opts = base_opts(&dir)?;
    unwritable_opts.signal_log = Some(
        SignalLogPath::try_new(locked_log.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    let mut r_unw = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::env_out(0, "", ""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
    ]);
    assert!(
        execute_babl_f_backtest_with_ports(&unwritable_opts, &mut r_unw, &clock, &temp_id).is_err()
    );
    drop(held_lock);
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn execute_backtest_burndown_error_paths_clean_up_and_fail_closed() -> Result<(), String> {
    let dir = fresh_dir("burndown-errors");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(9).ok_or("nz")?);
    let log_path = dir.join("ratified.jsonl");
    write_ratified_log(&log_path, "rule:unwrap")?;
    let mut prot = base_opts(&dir)?;
    prot.signal_log = Some(
        SignalLogPath::try_new(log_path.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    prot.rule_id = Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
    prot.burndown_mode = BurndownMode::DraftBranch;

    // QueuePlanTask dag-chart I/O error & non-zero exit
    let mut q_opts = prot.clone();
    q_opts.burndown_mode = BurndownMode::QueuePlanTask;
    q_opts.draft_branch = None;
    for final_step in [
        ScriptStep::Run(Err(ProcessError::IoFailed("missing dag-chart".to_owned()))),
        ScriptedRunner::err_out(1, "", "dag-chart failed"),
    ] {
        let mut r = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            final_step,
        ]);
        assert!(execute_babl_f_backtest_with_ports(&q_opts, &mut r, &clock, &temp_id).is_err());
    }

    // DraftBranch errors: worktree add fail, autofix non-zero, status fail, add fail, commit fail
    let mut d_opts = prot;
    d_opts.draft_branch =
        Some(DraftBranchName::try_new("draft/err".to_owned()).map_err(|e| e.to_string())?);
    let draft_tails: Vec<Vec<ScriptStep>> = vec![
        vec![ScriptedRunner::err_out(128, "", "branch exists")],
        vec![
            ScriptedRunner::ok_out(""),
            ScriptStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed(
                "autofix io".to_owned(),
            )))),
        ],
        vec![ScriptedRunner::ok_out(""), ScriptedRunner::env_out(1, "", "clippy fix failed")],
        vec![
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::err_out(1, "", "status fail"),
        ],
        vec![
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(" M a.rs\n"),
            ScriptedRunner::err_out(1, "", "add fail"),
        ],
        vec![
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(" M a.rs\n"),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(1, "", "commit fail"),
        ],
    ];
    for tail in draft_tails {
        let mut steps = vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ];
        steps.extend(tail);
        let mut r = ScriptedRunner::new(steps);
        assert!(execute_babl_f_backtest_with_ports(&d_opts, &mut r, &clock, &temp_id).is_err());
    }

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn execute_backtest_resolves_default_signal_log_and_fails_closed() -> Result<(), String> {
    let dir = fresh_dir("default-log");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = base_opts(&dir)?;
    opts.signal_log = None;

    let mut r_fail = ScriptedRunner::new(vec![ScriptedRunner::err_out(128, "", "not git")]);
    assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_fail, &clock, &temp_id).is_err());

    let common_git = dir.join("common-git");
    let mut r_ok = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(&format!("{}\n", common_git.display())),
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::env_out(0, "", ""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
    ]);
    let out = execute_babl_f_backtest_with_ports(&opts, &mut r_ok, &clock, &temp_id)
        .map_err(|e| e.to_string())?;
    assert!(std::path::Path::new(out.signal_log.as_str()).starts_with(&common_git));

    // Both signal_log and scratch_dir omitted -> single --git-common-dir call shared by both.
    let mut both_none = opts;
    both_none.scratch_dir = None;
    let mut r_both = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(&format!("{}\n", common_git.display())),
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::clippy_hit(),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::env_out(0, "", ""),
        ScriptedRunner::ok_out(""),
        ScriptedRunner::ok_out(""),
    ]);
    let out_both = execute_babl_f_backtest_with_ports(&both_none, &mut r_both, &clock, &temp_id)
        .map_err(|e| e.to_string())?;
    assert_eq!(out_both.verdict, BacktestVerdict::CleanCatch);

    // Default signal_log error on oversized common_git_dir and invalid temp_dir for default scratch_dir.
    let bad_temp = ManualTempIdPort::new(PathBuf::from("bad\ntemp"), NonZeroU32::MIN);
    let mut r_bad_temp = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(&format!("{}\n", common_git.display())),
        ScriptedRunner::ok_out(PARENT_OID),
    ]);
    assert!(
        execute_babl_f_backtest_with_ports(&both_none, &mut r_bad_temp, &clock, &bad_temp).is_err()
    );

    let mut scratch_none_only = base_opts(&dir)?;
    scratch_none_only.scratch_dir = None;
    let mut r_sc_fail = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::err_out(128, "", "not git"),
    ]);
    assert!(
        execute_babl_f_backtest_with_ports(&scratch_none_only, &mut r_sc_fail, &clock, &temp_id)
            .is_err()
    );
    let mut r_sc_bad_temp = ScriptedRunner::new(vec![
        ScriptedRunner::ok_out(PARENT_OID),
        ScriptedRunner::ok_out(".git\n"),
    ]);
    assert!(
        execute_babl_f_backtest_with_ports(
            &scratch_none_only,
            &mut r_sc_bad_temp,
            &clock,
            &bad_temp
        )
        .is_err()
    );
    let mut long_repo = base_opts(&dir)?;
    long_repo.signal_log = None;
    long_repo.repo_path = WatchRepoPath::try_new("r".repeat(4080)).map_err(|e| e.to_string())?;
    let mut r_long = ScriptedRunner::new(vec![ScriptedRunner::ok_out(&"g".repeat(12))]);
    assert!(execute_babl_f_backtest_with_ports(&long_repo, &mut r_long, &clock, &temp_id).is_err());

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

mod execute_babl_f_backtest_with_programs {
    use super::*;

    #[test]
    fn covers_program_validation_repo_isolated_scratch_burndown_and_errors() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(31).ok_or("nz")?);

        let opts = base_opts(&dir)?;
        let mut r_idle = ScriptedRunner::new(Vec::new());
        assert!(
            execute_babl_f_backtest_with_programs(
                &opts,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins { cargo: "", ..BacktestRuntimeBins::DEFAULT }
            )
            .is_err()
        );
        assert!(
            execute_babl_f_backtest_with_programs(
                &opts,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins { rule_prefix: "bad\nprefix", ..BacktestRuntimeBins::DEFAULT }
            )
            .is_err()
        );

        // Two distinct repositories without --scratch-dir create distinct per-repo backtest scratch dirs.
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        fs::create_dir_all(repo_a.join(".git")).map_err(|e| e.to_string())?;
        fs::create_dir_all(repo_b.join(".git")).map_err(|e| e.to_string())?;
        for (idx, repo_path) in [&repo_a, &repo_b].into_iter().enumerate() {
            let mut o = base_opts(&dir)?;
            o.repo_path = WatchRepoPath::try_new(repo_path.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?;
            o.scratch_dir = None;
            o.signal_log = if idx == 0 { None } else { o.signal_log };
            let mut steps = Vec::new();
            if idx == 0 {
                steps.push(ScriptedRunner::ok_out(".git\n"));
                steps.push(ScriptedRunner::ok_out(PARENT_OID));
            } else {
                steps.push(ScriptedRunner::ok_out(PARENT_OID));
                steps.push(ScriptedRunner::ok_out(".git\n"));
            }
            steps.extend([
                ScriptedRunner::ok_out(""),
                ScriptedRunner::clippy_hit(),
                ScriptedRunner::ok_out(""),
                ScriptedRunner::ok_out(""),
                ScriptedRunner::ok_out(""),
                ScriptedRunner::env_out(0, "ok", ""),
                ScriptedRunner::ok_out(""),
                ScriptedRunner::ok_out(""),
            ]);
            let mut r = ScriptedRunner::new(steps);
            let out = execute_babl_f_backtest_with_programs(
                &o,
                &mut r,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT,
            )
            .map_err(|e| e.to_string())?;
            assert_eq!(out.verdict, BacktestVerdict::CleanCatch);
            assert_eq!(out.cleaned_worktrees, 2);
        }
        let key_a = CommonGitDir::try_new(repo_a.join(".git").to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?
            .scratch_dir_key();
        let key_b = CommonGitDir::try_new(repo_b.join(".git").to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?
            .scratch_dir_key();
        assert_ne!(key_a, key_b);
        assert!(dir.join(BACKTEST_SCRATCH_ROOT_DIR_NAME).join(&key_a).is_dir());
        assert!(dir.join(BACKTEST_SCRATCH_ROOT_DIR_NAME).join(&key_b).is_dir());

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_burndown_modes_and_burndown_error_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-burndown");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(33).ok_or("nz")?);

        // Ratified QueuePlanTask and DraftBranch plus error propagation paths.
        let rat_log = dir.join("rat.jsonl");
        write_ratified_log(&rat_log, "rule:unwrap")?;
        let mut q_opts = base_opts(&dir)?;
        q_opts.signal_log = Some(
            SignalLogPath::try_new(rat_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        q_opts.rule_id =
            Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
        q_opts.burndown_mode = BurndownMode::QueuePlanTask;
        let mut qr = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out("queued"),
        ]);
        let q_out = execute_babl_f_backtest_with_programs(
            &q_opts,
            &mut qr,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(q_out.burndown.gate_status, BurndownGateStatus::Permitted);

        let mut d_opts = q_opts.clone();
        d_opts.burndown_mode = BurndownMode::DraftBranch;
        d_opts.draft_branch =
            Some(DraftBranchName::try_new("draft/ok".to_owned()).map_err(|e| e.to_string())?);
        let mut dr = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "fixed", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let d_out = execute_babl_f_backtest_with_programs(
            &d_opts,
            &mut dr,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(d_out.cleaned_worktrees, 3);

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_burndown_error_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-burndown-err");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(36).ok_or("nz")?);
        let rat_log = dir.join("rat.jsonl");
        write_ratified_log(&rat_log, "rule:unwrap")?;
        let mut q_opts = base_opts(&dir)?;
        q_opts.signal_log = Some(
            SignalLogPath::try_new(rat_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        q_opts.rule_id =
            Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
        q_opts.burndown_mode = BurndownMode::QueuePlanTask;
        let mut d_opts = q_opts.clone();
        d_opts.burndown_mode = BurndownMode::DraftBranch;
        d_opts.draft_branch =
            Some(DraftBranchName::try_new("draft/ok".to_owned()).map_err(|e| e.to_string())?);

        let mut queue_fail_runner = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(1, "", "qfail"),
        ]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &q_opts,
                &mut queue_fail_runner,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let mut draft_fail_runner = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(128, "", "dfail"),
        ]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &d_opts,
                &mut draft_fail_runner,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_discovery_setup_and_persistence_error_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-errors");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(34).ok_or("nz")?);
        let opts = base_opts(&dir)?;
        let mut r_idle = ScriptedRunner::new(Vec::new());

        let mut none_log = base_opts(&dir)?;
        none_log.signal_log = None;
        let mut r_no_git = ScriptedRunner::new(vec![ScriptedRunner::err_out(128, "", "no git")]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &none_log,
                &mut r_no_git,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );
        let mut long_log = none_log;
        long_log.repo_path = WatchRepoPath::try_new("r".repeat(4080)).map_err(|e| e.to_string())?;
        let mut r_long_common = ScriptedRunner::new(vec![ScriptedRunner::ok_out(&"g".repeat(12))]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &long_log,
                &mut r_long_common,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let mut dir_log = base_opts(&dir)?;
        dir_log.signal_log = Some(
            SignalLogPath::try_new(dir.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        assert!(
            execute_babl_f_backtest_with_programs(
                &dir_log,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let mut unrat = base_opts(&dir)?;
        unrat.burndown_mode = BurndownMode::QueuePlanTask;
        assert!(
            execute_babl_f_backtest_with_programs(
                &unrat,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let mut r_bad_parent = ScriptedRunner::new(vec![ScriptedRunner::err_out(128, "", "bad")]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &opts,
                &mut r_bad_parent,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_scratch_target_and_eval_error_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-setup-err");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(37).ok_or("nz")?);
        let opts = base_opts(&dir)?;

        let blocker = dir.join("blk");
        fs::write(&blocker, "x").map_err(|e| e.to_string())?;
        let mut bad_sc = base_opts(&dir)?;
        bad_sc.scratch_dir = Some(
            WatchScratchDir::try_new(blocker.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut r_sc = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &bad_sc,
                &mut r_sc,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let t_sc = dir.join("t-sc");
        fs::create_dir_all(&t_sc).map_err(|e| e.to_string())?;
        let tid_t = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(32).ok_or("nz")?);
        fs::write(t_sc.join(format!("{BACKTEST_TARGET_PREFIX}{}-32-1", &FIX_OID[..12])), "blk")
            .map_err(|e| e.to_string())?;
        let mut t_opts = base_opts(&dir)?;
        t_opts.scratch_dir = Some(
            WatchScratchDir::try_new(t_sc.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut r_t = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &t_opts,
                &mut r_t,
                &clock,
                &tid_t,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let mut r_eval_err = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::err_out(128, "", "wt"),
        ]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &opts,
                &mut r_eval_err,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_admit_overflow_and_append_error_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-append");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(35).ok_or("nz")?);
        let blocker = dir.join("blk");
        fs::write(&blocker, "x").map_err(|e| e.to_string())?;

        let ov_log = dir.join("ov.jsonl");
        write_overflow_log(&ov_log)?;
        let mut ov_o = base_opts(&dir)?;
        ov_o.signal_log = Some(
            SignalLogPath::try_new(ov_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut r_ov = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &ov_o,
                &mut r_ov,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );

        let locked_log = dir.join("locked-s.jsonl");
        fs::write(&locked_log, "").map_err(|e| e.to_string())?;
        let lock_f = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&locked_log)
            .map_err(|e| e.to_string())?;
        let held_lock = symbiote_babl_runner::lock_exclusive_file(lock_f, "hold programs log")
            .map_err(|e| e.to_string())?;
        let mut unw_o = base_opts(&dir)?;
        unw_o.signal_log = Some(
            SignalLogPath::try_new(locked_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut r_unw = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        assert!(
            execute_babl_f_backtest_with_programs(
                &unw_o,
                &mut r_unw,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );
        drop(held_lock);

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn fails_closed_when_pre_or_post_detector_did_not_run() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-did-not-run");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(38).ok_or("nz")?);
        let opts = base_opts(&dir)?;

        // Pre-fix signaled with error text -> Err, no signal written.
        let mut r_pre_sig = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_signaled("killed by signal"),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let pre_err = execute_babl_f_backtest_with_programs(
            &opts,
            &mut r_pre_sig,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .expect_err("signaled pre-fix detector must fail closed");
        assert!(pre_err.to_string().contains("pre-fix"));
        assert!(pre_err.to_string().contains("killed by signal"));
        assert!(!dir.join("signals.jsonl").exists());

        // Pre-fix DidNotRun with empty stdout/stderr covers fallback error excerpt.
        let mut r_pre_empty = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(101, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let empty_err = execute_babl_f_backtest_with_programs(
            &opts,
            &mut r_pre_empty,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .expect_err("empty compile failure must fail closed");
        assert!(empty_err.to_string().contains("no detector output"));

        // Post-fix compile error (exit 101 without matching clippy lint) -> Err, no signal written.
        let mut r_post_err = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(101, "", "error: could not compile"),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let post_err = execute_babl_f_backtest_with_programs(
            &opts,
            &mut r_post_err,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .expect_err("post-fix compile failure must fail closed");
        assert!(post_err.to_string().contains("post-fix"));
        assert!(post_err.to_string().contains("error: could not compile"));
        assert!(!dir.join("signals.jsonl").exists());

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod classify_detector_outcome {
    use super::*;

    #[test]
    fn enforces_signal_clean_findings_and_did_not_run_partition() {
        let one = NonZeroU32::MIN;
        let three = NonZeroU32::new(3).expect("non-zero");
        let ex0 = ProcessExit::SUCCESS;
        let ex1 = ProcessExit::Exited(ExitCode::new(1));
        let ex6 = ProcessExit::Exited(ExitCode::new(6));

        // Signal is always DidNotRun regardless of evidence flags.
        for confirmed_clean in [false, true] {
            for finding_exit_allowed in [false, true] {
                for findings in [None, Some(one), Some(three)] {
                    assert_eq!(
                        classify_detector_outcome(
                            ProcessExit::Signaled,
                            confirmed_clean,
                            finding_exit_allowed,
                            findings,
                        ),
                        DetectorRunOutcome::DidNotRun
                    );
                }
            }
        }

        // Exit 0 requires confirmed_clean.
        assert_eq!(classify_detector_outcome(ex0, true, false, None), DetectorRunOutcome::Clean);
        assert_eq!(
            classify_detector_outcome(ex0, true, true, Some(one)),
            DetectorRunOutcome::Clean
        );
        assert_eq!(
            classify_detector_outcome(ex0, false, true, Some(one)),
            DetectorRunOutcome::DidNotRun
        );

        // Non-zero exit requires both finding_exit_allowed and Some(count).
        assert_eq!(
            classify_detector_outcome(ex1, true, true, Some(three)),
            DetectorRunOutcome::Findings(three)
        );
        assert_eq!(classify_detector_outcome(ex1, true, true, None), DetectorRunOutcome::DidNotRun);
        assert_eq!(
            classify_detector_outcome(ex6, true, false, Some(one)),
            DetectorRunOutcome::DidNotRun
        );
    }
}

mod decide_backtest_evaluation {
    use super::*;

    #[test]
    fn covers_all_nine_outcome_pairs_and_fails_closed_on_did_not_run() {
        let one = NonZeroU32::MIN;
        let two = NonZeroU32::new(2).expect("non-zero");

        // Any DidNotRun on either side returns None.
        for other in [
            DetectorRunOutcome::Clean,
            DetectorRunOutcome::Findings(one),
            DetectorRunOutcome::DidNotRun,
        ] {
            assert_eq!(decide_backtest_evaluation(DetectorRunOutcome::DidNotRun, other), None);
            assert_eq!(decide_backtest_evaluation(other, DetectorRunOutcome::DidNotRun), None);
        }

        assert_eq!(
            decide_backtest_evaluation(DetectorRunOutcome::Clean, DetectorRunOutcome::Clean),
            Some(BacktestEvaluation {
                pre_fix_caught: false,
                post_fix_false_positives: 0,
                verdict: BacktestVerdict::MissedPreFix,
            })
        );
        assert_eq!(
            decide_backtest_evaluation(
                DetectorRunOutcome::Clean,
                DetectorRunOutcome::Findings(two)
            ),
            Some(BacktestEvaluation {
                pre_fix_caught: false,
                post_fix_false_positives: 2,
                verdict: BacktestVerdict::MissedPreFix,
            })
        );
        assert_eq!(
            decide_backtest_evaluation(
                DetectorRunOutcome::Findings(one),
                DetectorRunOutcome::Clean
            ),
            Some(BacktestEvaluation {
                pre_fix_caught: true,
                post_fix_false_positives: 0,
                verdict: BacktestVerdict::CleanCatch,
            })
        );
        assert_eq!(
            decide_backtest_evaluation(
                DetectorRunOutcome::Findings(one),
                DetectorRunOutcome::Findings(two)
            ),
            Some(BacktestEvaluation {
                pre_fix_caught: true,
                post_fix_false_positives: 2,
                verdict: BacktestVerdict::PostFixFalsePositive,
            })
        );
    }
}

mod detector_command_spec {
    use super::*;

    #[test]
    fn emits_structured_flags_for_clippy_and_ast_grep_scan() -> Result<(), String> {
        let dir = fresh_dir("rti-detector-cmd");
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let wd = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        let lint =
            CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;
        let clippy = detector_command_spec(
            CandidateDetectorKind::ClippyConfig,
            &lint,
            wd.clone(),
            &programs,
        );
        assert_eq!(clippy.program.as_str(), "cargo");
        assert_eq!(
            clippy.args.as_slice(),
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--message-format=json",
                "--",
                "-D",
                "clippy::unwrap_used",
            ]
        );

        let yml = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        let scan_yml =
            detector_command_spec(CandidateDetectorKind::AstGrepRule, &yml, wd.clone(), &programs);
        assert_eq!(scan_yml.program.as_str(), "ast-grep");
        assert_eq!(
            scan_yml.args.as_slice(),
            ["scan", "--rule", "rule.yml", "--error", "--json=stream", "."]
        );

        let long_rule =
            CandidateSpec::try_new("rule.yaml".to_owned()).map_err(|e| e.to_string())?;
        let scan_long = detector_command_spec(
            CandidateDetectorKind::AstGrepRule,
            &long_rule,
            wd.clone(),
            &programs,
        );
        assert_eq!(scan_long.args.as_slice()[0], "scan");

        let pat = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let run_pat =
            detector_command_spec(CandidateDetectorKind::AstGrepRule, &pat, wd.clone(), &programs);
        assert_eq!(
            run_pat.args.as_slice(),
            ["run", "--pattern", "$X.unwrap()", "--lang", "rust", "--error", "."]
        );

        let verify_all = CandidateSpec::try_new("verify".to_owned()).map_err(|e| e.to_string())?;
        let v_all = detector_command_spec(
            CandidateDetectorKind::XtaskVerifyCheck,
            &verify_all,
            wd.clone(),
            &programs,
        );
        assert_eq!(v_all.args.as_slice(), ["xtask", "verify"]);

        let chk = CandidateSpec::try_new("glossary".to_owned()).map_err(|e| e.to_string())?;
        let v_chk = detector_command_spec(
            CandidateDetectorKind::XtaskVerifyCheck,
            &chk,
            wd.clone(),
            &programs,
        );
        assert_eq!(v_chk.args.as_slice(), ["xtask", "verify", "--check", "glossary"]);

        let gen_spec =
            detector_command_spec(CandidateDetectorKind::GeneratorImprovement, &chk, wd, &programs);
        assert_eq!(gen_spec.program.as_str(), "cargo");
        assert_eq!(gen_spec.args.as_slice(), ["test", "--workspace", "glossary"]);

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod classify_detector_run {
    use super::*;

    #[test]
    fn classifies_clippy_findings_compile_errors_groups_and_signals() -> Result<(), String> {
        let lint =
            CandidateSpec::try_new("clippy::unwrap-used".to_owned()).map_err(|e| e.to_string())?;
        let group =
            CandidateSpec::try_new("clippy::pedantic".to_owned()).map_err(|e| e.to_string())?;
        let ex0 = ProcessExit::SUCCESS;
        let ex1 = ProcessExit::Exited(ExitCode::new(1));
        let ex101 = ProcessExit::Exited(ExitCode::new(101));

        // Clean exit 0, signaled, and non-101 exit.
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::ClippyConfig,
                &lint,
                &ProcessOutput::new(ex0, "", ""),
            ),
            ClassifiedDetectorRun { outcome: DetectorRunOutcome::Clean, witness: None }
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::ClippyConfig,
                &lint,
                &ProcessOutput::new(ProcessExit::Signaled, "", "killed"),
            )
            .outcome,
            DetectorRunOutcome::DidNotRun
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::ClippyConfig,
                &lint,
                &ProcessOutput::new(ex1, "", "bad flag"),
            )
            .outcome,
            DetectorRunOutcome::DidNotRun
        );

        // Compile error (exit 101 with non-matching error code or null code) -> DidNotRun.
        let compile_err_json = concat!(
            "not json\n",
            r#"{"reason":"build-finished","success":false}"#,
            "\n",
            r#"{"reason":"compiler-message"}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"warning","message":"w","code":{"code":"clippy::unwrap_used"}}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"error","message":"syntax error","code":null,"children":[{"level":"note","message":"unrelated note"},{"level":"note","message":"requested on the command line with `-D clippy::other`"}]}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"error","message":"type mismatch","code":{"code":"E0308"},"children":[]}}"#,
            "\n"
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::ClippyConfig,
                &lint,
                &ProcessOutput::new(ex101, compile_err_json, "error: could not compile"),
            ),
            ClassifiedDetectorRun { outcome: DetectorRunOutcome::DidNotRun, witness: None }
        );

        // Matching lint findings count only matching error messages, with rendered witness.
        let two_hits = concat!(
            r#"{"reason":"compiler-message","message":{"level":"error","message":"used unwrap","code":{"code":"clippy::unwrap_used"},"rendered":"src/lib.rs:1: error: clippy::unwrap_used\n"}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"error","message":"second unwrap","code":{"code":"CLIPPY::UNWRAP_USED"}}}"#,
            "\n"
        );
        let res = classify_detector_run(
            CandidateDetectorKind::ClippyConfig,
            &lint,
            &ProcessOutput::new(ex101, two_hits, ""),
        );
        assert_eq!(res.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(2).expect("2")));
        assert_eq!(res.witness.as_deref(), Some("src/lib.rs:1: error: clippy::unwrap_used"));

        // Lint group matched via children note and summary fallback when rendered is absent.
        let group_hit = concat!(
            r#"{"reason":"compiler-message","message":{"level":"error","message":"doc markdown issue","code":{"code":"clippy::doc_markdown"},"children":[{"level":"note","message":"requested on the command line with `-D clippy::pedantic`"}]}}"#,
            "\n"
        );
        let g_res = classify_detector_run(
            CandidateDetectorKind::ClippyConfig,
            &group,
            &ProcessOutput::new(ex101, group_hit, ""),
        );
        assert_eq!(g_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        assert_eq!(g_res.witness.as_deref(), Some("doc markdown issue"));

        // Matching lint with blank rendered/message falls back to stderr/default witness.
        let blank_hit = concat!(
            r#"{"reason":"compiler-message","message":{"level":"error","message":"","rendered":"  ","code":{"code":"clippy::unwrap_used"}}}"#,
            "\n"
        );
        let b_res = classify_detector_run(
            CandidateDetectorKind::ClippyConfig,
            &lint,
            &ProcessOutput::new(ex101, blank_hit, ""),
        );
        assert_eq!(b_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        assert!(b_res.witness.is_some());
        Ok(())
    }

    #[test]
    fn classifies_ast_grep_json_stream_array_summary_and_errors() -> Result<(), String> {
        let rule = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        let ex0 = ProcessExit::SUCCESS;
        let ex1 = ProcessExit::Exited(ExitCode::new(1));
        let ex6 = ProcessExit::Exited(ExitCode::new(6));

        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::AstGrepRule,
                &rule,
                &ProcessOutput::new(ex0, "", ""),
            ),
            ClassifiedDetectorRun { outcome: DetectorRunOutcome::Clean, witness: None }
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::AstGrepRule,
                &rule,
                &ProcessOutput::new(ex6, "", "Error: Cannot read rule"),
            ),
            ClassifiedDetectorRun { outcome: DetectorRunOutcome::DidNotRun, witness: None }
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::AstGrepRule,
                &rule,
                &ProcessOutput::new(ProcessExit::Signaled, "", ""),
            ),
            ClassifiedDetectorRun { outcome: DetectorRunOutcome::DidNotRun, witness: None }
        );

        // JSON array: empty -> DidNotRun; populated -> exact object count and witness variants.
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::AstGrepRule,
                &rule,
                &ProcessOutput::new(ex1, "[]", ""),
            )
            .outcome,
            DetectorRunOutcome::DidNotRun
        );
        let arr = r#"[{"file":"src/a.rs","range":{"start":{"line":4}},"message":"ban unwrap"},{"file":"src/b.rs","ruleId":"unwrap"},42]"#;
        let arr_res = classify_detector_run(
            CandidateDetectorKind::AstGrepRule,
            &rule,
            &ProcessOutput::new(ex1, arr, ""),
        );
        assert_eq!(arr_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(2).expect("2")));
        assert_eq!(arr_res.witness.as_deref(), Some("src/a.rs:5: ban unwrap"));

        // Witness formatting variants: (file, None, detail), (None, None, detail), (file, None, None), (None, None, None).
        for (json_line, expected_witness) in [
            (r#"{"file":"src/a.rs","ruleId":"r1"}"#, Some("src/a.rs: r1")),
            (r#"{"text":"x.unwrap()"}"#, Some("x.unwrap()")),
            (r#"{"file":"src/only.rs"}"#, Some("src/only.rs")),
            ("{}", None),
        ] {
            let res = classify_detector_run(
                CandidateDetectorKind::AstGrepRule,
                &rule,
                &ProcessOutput::new(ex1, format!("{json_line}\nnot-json\n123\n"), ""),
            );
            assert_eq!(res.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
            if let Some(expected) = expected_witness {
                assert_eq!(res.witness.as_deref(), Some(expected));
            } else {
                assert!(res.witness.is_some());
            }
        }

        // Multiple NDJSON stream objects count accurately.
        let stream = "{\"file\":\"a.rs\",\"text\":\"u1\"}\n{\"file\":\"b.rs\",\"text\":\"u2\"}\n";
        let st_res = classify_detector_run(
            CandidateDetectorKind::AstGrepRule,
            &rule,
            &ProcessOutput::new(ex1, stream, "Error: 2 error(s) found in code.\n"),
        );
        assert_eq!(st_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(2).expect("2")));

        // Plain-text error summary count on stderr and stdout, plus zero-summary and bare fallback.
        let sum_err = classify_detector_run(
            CandidateDetectorKind::AstGrepRule,
            &rule,
            &ProcessOutput::new(ex1, "", "Error: 3 error(s) found in code.\n"),
        );
        assert_eq!(sum_err.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(3).expect("3")));
        let sum_out = classify_detector_run(
            CandidateDetectorKind::AstGrepRule,
            &rule,
            &ProcessOutput::new(ex1, "Error: 4 error(s) found in code.\n", ""),
        );
        assert_eq!(sum_out.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(4).expect("4")));
        let bare = classify_detector_run(
            CandidateDetectorKind::AstGrepRule,
            &rule,
            &ProcessOutput::new(
                ex1,
                "[not-json\n",
                "Error: unrelated\nError: abc error(s) found in code.\nError: 0 error(s) found in code.\nline2\nline3\n",
            ),
        );
        assert_eq!(bare.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        let empty = classify_detector_run(
            CandidateDetectorKind::AstGrepRule,
            &rule,
            &ProcessOutput::new(ex1, "", ""),
        );
        assert_eq!(empty.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        assert_eq!(empty.witness.as_deref(), Some("ast_grep_rule detector reported findings"));
        Ok(())
    }

    #[test]
    fn classifies_xtask_verify_outcomes() -> Result<(), String> {
        let verify_all = CandidateSpec::try_new("verify".to_owned()).map_err(|e| e.to_string())?;
        let glossary = CandidateSpec::try_new("glossary".to_owned()).map_err(|e| e.to_string())?;
        let ex0 = ProcessExit::SUCCESS;
        let ex1 = ProcessExit::Exited(ExitCode::new(1));
        let ex101 = ProcessExit::Exited(ExitCode::new(101));

        // XtaskVerifyCheck: clean confirmation, named check confirmation, failures, and invocation errors.
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::XtaskVerifyCheck,
                &verify_all,
                &ProcessOutput::new(ex0, "verify: passed no-Python\n", ""),
            )
            .outcome,
            DetectorRunOutcome::Clean
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::XtaskVerifyCheck,
                &verify_all,
                &ProcessOutput::new(ex0, "ok\n", ""),
            )
            .outcome,
            DetectorRunOutcome::DidNotRun
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::XtaskVerifyCheck,
                &glossary,
                &ProcessOutput::new(ex0, "verify: passed glossary\n", ""),
            )
            .outcome,
            DetectorRunOutcome::Clean
        );
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::XtaskVerifyCheck,
                &glossary,
                &ProcessOutput::new(ex0, "verify: passed no-Python\n", ""),
            )
            .outcome,
            DetectorRunOutcome::DidNotRun
        );
        let vf_all = classify_detector_run(
            CandidateDetectorKind::XtaskVerifyCheck,
            &verify_all,
            &ProcessOutput::new(ex1, "", "xtask `verify` failed: violation\n"),
        );
        assert_eq!(vf_all.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        assert_eq!(vf_all.witness.as_deref(), Some("xtask `verify` failed: violation"));
        let vf_named = classify_detector_run(
            CandidateDetectorKind::XtaskVerifyCheck,
            &glossary,
            &ProcessOutput::new(ex1, "xtask `verify` failed: glossary synonym found\n", ""),
        );
        assert_eq!(vf_named.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        assert_eq!(
            vf_named.witness.as_deref(),
            Some("xtask `verify` failed: glossary synonym found")
        );
        // Unrelated check failure, invocation errors, compile failure (101), or signal -> DidNotRun.
        for bad_out in [
            ProcessOutput::new(ex1, "", "xtask `verify` failed: other_check failed\n"),
            ProcessOutput::new(ex1, "", "xtask `verify` failed: unknown verify check glossary\n"),
            ProcessOutput::new(ex1, "xtask `verify` failed: unexpected argument glossary\n", ""),
            ProcessOutput::new(ex1, "", "some other error\n"),
            ProcessOutput::new(ex101, "", "error: could not compile `xtask`\n"),
            ProcessOutput::new(ProcessExit::Signaled, "", ""),
        ] {
            assert_eq!(
                classify_detector_run(
                    CandidateDetectorKind::XtaskVerifyCheck,
                    &glossary,
                    &bad_out,
                )
                .outcome,
                DetectorRunOutcome::DidNotRun
            );
        }
        Ok(())
    }

    #[test]
    fn classifies_generator_improvement_outcomes() -> Result<(), String> {
        let test_spec = CandidateSpec::try_new("babl_20".to_owned()).map_err(|e| e.to_string())?;
        let ex0 = ProcessExit::SUCCESS;
        let ex1 = ProcessExit::Exited(ExitCode::new(1));
        let ex101 = ProcessExit::Exited(ExitCode::new(101));

        // GeneratorImprovement: passing >= 1 test, 0 tests, malformed summary, failing tests, compile error, signal.
        assert_eq!(
            classify_detector_run(
                CandidateDetectorKind::GeneratorImprovement,
                &test_spec,
                &ProcessOutput::new(
                    ex0,
                    "running 0 tests\ntest result: ok. 0 passed; 0 failed;\nrunning 2 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored;\n",
                    "",
                ),
            )
            .outcome,
            DetectorRunOutcome::Clean
        );
        for bad_gen in [
            ProcessOutput::new(ex0, "running 0 tests\ntest result: ok. 0 passed; 0 failed;\n", ""),
            ProcessOutput::new(
                ex0,
                "test result: malformed without dot\ntest result: ok. x passed; y failed;\n",
                "",
            ),
            ProcessOutput::new(ex0, "test result: ok. 1 passed; 1 failed;\n", ""),
            ProcessOutput::new(ex101, "", "error: could not compile\n"),
            ProcessOutput::new(ex101, "test result: ok. 1 passed; 0 failed;\n", ""),
            ProcessOutput::new(ex1, "test result: FAILED. 0 passed; 1 failed;\n", ""),
            ProcessOutput::new(ProcessExit::Signaled, "", ""),
        ] {
            assert_eq!(
                classify_detector_run(
                    CandidateDetectorKind::GeneratorImprovement,
                    &test_spec,
                    &bad_gen,
                )
                .outcome,
                DetectorRunOutcome::DidNotRun
            );
        }
        let g_fail = classify_detector_run(
            CandidateDetectorKind::GeneratorImprovement,
            &test_spec,
            &ProcessOutput::new(
                ex101,
                "running 2 tests\ntest babl_20::a ... FAILED\ntest babl_20::b ... FAILED\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n",
                "",
            ),
        );
        assert_eq!(g_fail.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(2).expect("2")));
        assert_eq!(g_fail.witness.as_deref(), Some("test babl_20::a ... FAILED"));
        let g_fail_summary_only = classify_detector_run(
            CandidateDetectorKind::GeneratorImprovement,
            &test_spec,
            &ProcessOutput::new(ex101, "test result: FAILED. 0 passed; 1 failed;\n", ""),
        );
        assert_eq!(g_fail_summary_only.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
        assert_eq!(
            g_fail_summary_only.witness.as_deref(),
            Some("test result: FAILED. 0 passed; 1 failed;")
        );
        Ok(())
    }
}
