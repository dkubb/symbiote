use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner, SharedBuildCacheMode,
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
    BACKTEST_INLINE_PATTERN_RULE_ID, BACKTEST_RULE_ID_SLUG_MAX_LEN, BACKTEST_RULE_STAGE_PREFIX,
    BACKTEST_SCRATCH_ROOT_DIR_NAME, BACKTEST_SHORT_DIGEST_HEX_LEN, BACKTEST_TARGET_PREFIX,
    BACKTEST_WORKTREE_PREFIX, BURNDOWN_TASK_ID_SLUG_MAX_LEN, BablFBacktestOptions,
    BacktestEvaluation, BacktestPrograms, BacktestRuntimeBins, BurndownReport,
    CandidateRuleFileRequirement, ClassifiedDetectorRun, DEFAULT_BACKTEST_PLAN_FILE,
    DEFAULT_BACKTEST_TIMEOUT_SECS, DetectorRunOutcome, DraftBranchCommitAction, DraftBranchName,
    DraftBranchRefAvailability, QueuePlanTaskDisposition, RatifiedCandidateCheck,
    ResolvedCandidateContent, RuleFileResolution, RuleFileTargetValidity, StagedRuleFile,
    UnratifiedRuleGuidance, admit_and_encode_backtest_event, ast_grep_rule_yaml_has_fix,
    autofix_command_spec, autofix_tool_fits_detector, build_ast_grep_inline_pattern_rule,
    build_backtest_event_from_summary, build_maintenance_footprint,
    candidate_rule_file_requirement, candidate_short_digest_hex, clamp_finding_count,
    classify_detector_outcome, classify_detector_run, classify_draft_branch_ref_check,
    classify_queue_plan_task_outcome, classify_rule_file_target, classify_unratified_rule_guidance,
    dag_chart_add_command_spec, dag_chart_show_command_spec, decide_backtest_evaluation,
    decide_draft_branch_commit, decide_rule_file_resolution, default_autofix_tool_for,
    derive_burndown_task_id, derive_default_rule_id_with_content,
    derive_default_rule_id_with_prefix, detector_command_spec,
    evaluate_commit_in_detached_worktree, execute_babl_f_backtest_with_ports,
    execute_babl_f_backtest_with_programs, execute_draft_branch_burndown,
    existing_burndown_task_matches_json, format_burndown_task_description,
    format_burndown_task_title, is_dag_chart_duplicate_task_stderr,
    measure_candidate_spec_footprint, measure_candidate_spec_footprint_from_bytes,
    parse_autofix_tool_kind_arg, parse_backtest_repo_path, parse_backtest_rule_id,
    parse_backtest_summary, parse_backtest_working_dir, parse_burndown_mode_arg,
    parse_candidate_detector_kind_arg, parse_porcelain_changed_files, prepare_isolated_target_dir,
    prepare_staged_rule_file, prepare_staged_rule_file_with_io, read_candidate_rule_file_bytes,
    resolve_autofix_tool, resolve_backtest_plan_file, resolve_candidate_content,
    resolve_draft_autofix_tool, verify_ratified_rule_candidate,
};
use symbiote_babl_runner::review::SignalLogPath;
use symbiote_babl_runner::types::{OutputFormat, PlanPath};
use symbiote_babl_runner::watch::{
    CommonGitDir, WatchRepoPath, WatchScratchDir, default_scratch_dir_under, scratch_dir_key,
};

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
        Some(AutofixToolKind::AstGrepRewrite)
    );
    assert_eq!(
        default_autofix_tool_for(CandidateDetectorKind::ClippyConfig),
        Some(AutofixToolKind::ClippyFix)
    );
    assert_eq!(default_autofix_tool_for(CandidateDetectorKind::XtaskVerifyCheck), None);
    assert_eq!(default_autofix_tool_for(CandidateDetectorKind::GeneratorImprovement), None);

    let sym_only = CandidateSpec::try_new("---".to_owned()).map_err(|e| e.to_string())?;
    let derived_fallback = derive_default_rule_id_with_prefix(
        "backtest",
        CandidateDetectorKind::ClippyConfig,
        &sym_only,
    )
    .map_err(|e| e.to_string())?;
    let sym_digest =
        candidate_short_digest_hex(CandidateDetectorKind::ClippyConfig, &sym_only, None);
    assert_eq!(derived_fallback.as_str(), format!("backtest:clippy_config:candidate-{sym_digest}"));
    let trailing = CandidateSpec::try_new("foo---".to_owned()).map_err(|e| e.to_string())?;
    let trailing_digest =
        candidate_short_digest_hex(CandidateDetectorKind::ClippyConfig, &trailing, None);
    assert_eq!(
        derive_default_rule_id_with_prefix(
            "backtest",
            CandidateDetectorKind::ClippyConfig,
            &trailing
        )
        .map_err(|e| e.to_string())?
        .as_str(),
        format!("backtest:clippy_config:foo-{trailing_digest}")
    );
    let long_spec = CandidateSpec::try_new("a".repeat(120)).map_err(|e| e.to_string())?;
    let derived_long = derive_default_rule_id_with_prefix(
        "backtest",
        CandidateDetectorKind::ClippyConfig,
        &long_spec,
    )
    .map_err(|e| e.to_string())?;
    assert!(derived_long.as_str().starts_with("backtest:clippy_config:"));
    assert!(
        derive_burndown_task_id(&derived_fallback)
            .starts_with("T-BURNDOWN-BACKTEST-CLIPPY-CONFIG-CANDIDATE-")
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
        parse_porcelain_changed_files(" M src/lib.rs\0?? a.rs\0").map_err(|e| e.to_string())?,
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
    let inline_pat_cmd =
        detector_command_spec(CandidateDetectorKind::AstGrepRule, &pat, wd.clone(), &programs);
    assert_eq!(inline_pat_cmd.args.as_slice()[0], "scan");
    assert_eq!(inline_pat_cmd.args.as_slice()[1], "--inline-rules");
    assert_eq!(inline_pat_cmd.args.as_slice()[2], build_ast_grep_inline_pattern_rule(&pat));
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
    let clippy_cmd =
        autofix_command_spec(AutofixToolKind::ClippyFix, &inline_spec, wd.clone(), &programs);
    assert_eq!(clippy_cmd.program.as_str(), "cargo");
    assert_eq!(
        clippy_cmd.args.as_slice(),
        [
            "clippy",
            "--fix",
            "--allow-dirty",
            "--allow-staged",
            "--workspace",
            "--all-targets",
            "--",
            "-A",
            "warnings",
            "--force-warn",
            "clippy::unwrap_used",
        ]
    );
    let short_cmd =
        autofix_command_spec(AutofixToolKind::AstGrepRewrite, &short_rule, wd.clone(), &programs);
    assert_eq!(short_cmd.program.as_str(), "ast-grep");
    assert_eq!(short_cmd.args.as_slice(), ["scan", "--rule", "rule.yml", "--update-all", "."]);
    let long_cmd = autofix_command_spec(AutofixToolKind::AstGrepRewrite, &long_rule, wd, &programs);
    assert_eq!(long_cmd.program.as_str(), "ast-grep");
    assert_eq!(long_cmd.args.as_slice(), ["scan", "--rule", "rule.yaml", "--update-all", "."]);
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
        candidate_check: None,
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
    let expected_sc =
        default_scratch_dir_under(&expected_common, &dir, BACKTEST_SCRATCH_ROOT_DIR_NAME)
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
    assert_eq!(
        q_out.burndown.candidate_check,
        Some(RatifiedCandidateCheck::UnverifiedExplicitRuleId)
    );
    let expected_task_id = derive_burndown_task_id(
        &RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?,
    );
    assert_eq!(q_out.burndown.queued_task_id.as_deref(), Some(expected_task_id.as_str()));

    // 3. Ratified DraftBranch with changed files AND without changed files
    for porcelain in [" M src/lib.rs\0", ""] {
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
            ScriptedRunner::err_out(1, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "fixed", ""),
            ScriptedRunner::ok_out(porcelain),
        ];
        if !porcelain.is_empty() {
            let ok = ScriptedRunner::ok_out;
            steps.extend([ok(""), ok(""), ok(FIX_OID), ok("")]);
        }
        steps.extend([ScriptedRunner::ok_out(""), ScriptedRunner::ok_out("")]);
        let mut d_runner = ScriptedRunner::new(steps);
        let d_out = execute_babl_f_backtest_with_ports(&d_opts, &mut d_runner, &clock, &temp_id)
            .map_err(|e| e.to_string())?;
        assert_eq!(d_out.cleaned_worktrees, 3);
        assert_eq!(d_out.burndown.changed_files.is_empty(), porcelain.is_empty());
        assert_eq!(
            d_out.burndown.draft_branch.as_deref(),
            (!porcelain.is_empty()).then_some("draft/unwrap")
        );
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

    // DraftBranch errors: pre-existing branch, show-ref fail, worktree add fail, autofix errors, status/add/commit/branch fail
    let mut d_opts = prot;
    d_opts.draft_branch =
        Some(DraftBranchName::try_new("draft/err".to_owned()).map_err(|e| e.to_string())?);
    let avail = || ScriptedRunner::err_out(1, "", "");
    let ok = || ScriptedRunner::ok_out("");
    let env_ok = || ScriptedRunner::env_out(0, "", "");
    let draft_tails: Vec<Vec<ScriptStep>> = vec![
        vec![ok()],
        vec![ScriptedRunner::err_out(128, "", "show-ref fail")],
        vec![avail(), ScriptedRunner::err_out(128, "", "worktree add fail")],
        vec![
            avail(),
            ok(),
            ScriptStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed(
                "autofix io".to_owned(),
            )))),
        ],
        vec![avail(), ok(), ScriptedRunner::env_out(1, "", "clippy fix failed")],
        vec![avail(), ok(), env_ok(), ScriptedRunner::err_out(1, "", "status fail")],
        vec![avail(), ok(), env_ok(), ScriptedRunner::ok_out(" M a.rs\n")],
        vec![
            avail(),
            ok(),
            env_ok(),
            ScriptedRunner::ok_out(" M a.rs\0"),
            ScriptedRunner::err_out(1, "", "add fail"),
        ],
        vec![
            avail(),
            ok(),
            env_ok(),
            ScriptedRunner::ok_out(" M a.rs\0"),
            ok(),
            ScriptedRunner::err_out(1, "", "commit fail"),
        ],
        vec![
            avail(),
            ok(),
            env_ok(),
            ScriptedRunner::ok_out(" M a.rs\0"),
            ok(),
            ok(),
            ScriptedRunner::err_out(128, "", "branch exists"),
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
        let key_a = scratch_dir_key(
            &CommonGitDir::try_new(repo_a.join(".git").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let key_b = scratch_dir_key(
            &CommonGitDir::try_new(repo_b.join(".git").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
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
        let expected_default_plan = dir.join(DEFAULT_BACKTEST_PLAN_FILE);
        let expected_task_id = derive_burndown_task_id(&q_out.rule_id);
        assert_eq!(
            q_out.burndown.plan_file.as_deref(),
            Some(expected_default_plan.to_string_lossy().as_ref())
        );
        let last_cmd = qr.recorded.last().ok_or("missing dag-chart command")?;
        assert_eq!(last_cmd.program.as_str(), "dag-chart");
        assert_eq!(
            last_cmd.args.as_slice(),
            &[
                "--file".to_owned(),
                expected_default_plan.to_string_lossy().into_owned(),
                "add".to_owned(),
                "--title".to_owned(),
                "Burn down ratified rule rule:unwrap".to_owned(),
                "--description".to_owned(),
                format!(
                    "Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {FIX_OID}"
                ),
                expected_task_id,
            ]
        );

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
            ScriptedRunner::err_out(1, "", ""),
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
        assert_eq!(d_out.burndown.draft_branch, None);

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_idempotent_queue_reuse_and_explicit_plan_path() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-reuse");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(38).ok_or("nz")?);
        let rat_log = dir.join("rat.jsonl");
        write_ratified_log(&rat_log, "rule:unwrap")?;
        let rule = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let task_id = derive_burndown_task_id(&rule);
        let mut reuse_opts = base_opts(&dir)?;
        reuse_opts.signal_log = Some(
            SignalLogPath::try_new(rat_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        reuse_opts.rule_id = Some(rule);
        reuse_opts.burndown_mode = BurndownMode::QueuePlanTask;
        reuse_opts.plan_file =
            Some(PlanPath::try_new("custom/plan.yaml".to_owned()).map_err(|e| e.to_string())?);
        let show_ok_json = format!(
            r#"{{"id":"{task_id}","title":"Burn down ratified rule rule:unwrap","description":"Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {PARENT_OID}","status":"pending"}}"#
        );
        let log_before_reuse = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;
        let mut qr_reuse = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(1, "", &format!("Error: task already exists: {task_id}\n")),
            ScriptedRunner::ok_out(&show_ok_json),
        ]);
        let reuse_out = execute_babl_f_backtest_with_programs(
            &reuse_opts,
            &mut qr_reuse,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(reuse_out.burndown.plan_file.as_deref(), Some("custom/plan.yaml"));
        assert_eq!(reuse_out.burndown.queued_task_id.as_deref(), Some(task_id.as_str()));
        let log_after_reuse = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;
        assert!(log_after_reuse.len() > log_before_reuse.len());
        let show_cmd = qr_reuse.recorded.last().ok_or("missing show command")?;
        assert_eq!(show_cmd.program.as_str(), "dag-chart");
        assert_eq!(
            show_cmd.args.as_slice(),
            &["--file".to_owned(), "custom/plan.yaml".to_owned(), "show".to_owned(), task_id]
        );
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

        let log_before = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;

        // Oversized default plan path fails closed before invoking git.
        let mut long_repo_q = q_opts.clone();
        long_repo_q.repo_path =
            WatchRepoPath::try_new("r".repeat(4092)).map_err(|e| e.to_string())?;
        let mut idle_runner = ScriptedRunner::new(Vec::new());
        assert!(
            execute_babl_f_backtest_with_programs(
                &long_repo_q,
                &mut idle_runner,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );
        assert_eq!(idle_runner.recorded.len(), 0);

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
        assert_eq!(fs::read_to_string(&rat_log).map_err(|e| e.to_string())?, log_before);

        // Incompatible detector/autofix and ast-grep without fix fail closed before invoking git.
        let mut no_autofix_draft = d_opts.clone();
        no_autofix_draft.detector_kind = CandidateDetectorKind::GeneratorImprovement;
        let mut idle_draft = ScriptedRunner::new(Vec::new());
        assert!(
            execute_babl_f_backtest_with_programs(
                &no_autofix_draft,
                &mut idle_draft,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );
        assert_eq!(idle_draft.recorded.len(), 0);
        assert_eq!(fs::read_to_string(&rat_log).map_err(|e| e.to_string())?, log_before);

        let mut mismatch_draft = d_opts;
        mismatch_draft.autofix_tool = Some(AutofixToolKind::AstGrepRewrite);
        let mut idle_mismatch = ScriptedRunner::new(Vec::new());
        assert!(
            execute_babl_f_backtest_with_programs(
                &mismatch_draft,
                &mut idle_mismatch,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            )
            .is_err()
        );
        assert_eq!(idle_mismatch.recorded.len(), 0);
        assert_eq!(fs::read_to_string(&rat_log).map_err(|e| e.to_string())?, log_before);

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_queue_plan_task_error_paths_without_polluting_log() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-queue-err");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(39).ok_or("nz")?);
        let rat_log = dir.join("rat.jsonl");
        write_ratified_log(&rat_log, "rule:unwrap")?;
        let rule = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let task_id = derive_burndown_task_id(&rule);
        let dup_err = format!("Error: task already exists: {task_id}\n");
        let mut q_opts = base_opts(&dir)?;
        q_opts.signal_log = Some(
            SignalLogPath::try_new(rat_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        q_opts.rule_id = Some(rule);
        q_opts.burndown_mode = BurndownMode::QueuePlanTask;
        let log_before = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;

        // Queue failures: add I/O error, non-duplicate add exit, duplicate + show mismatch,
        // duplicate + show non-zero exit, and duplicate + show I/O error.
        let queue_fail_tails: Vec<Vec<ScriptStep>> = vec![
            vec![ScriptStep::Run(Err(ProcessError::IoFailed("add io".to_owned())))],
            vec![ScriptedRunner::err_out(1, "", "qfail")],
            vec![
                ScriptedRunner::err_out(1, "", &dup_err),
                ScriptedRunner::ok_out(&format!(
                    r#"{{"id":"{task_id}","title":"Other task","description":"Other"}}"#
                )),
            ],
            vec![
                ScriptedRunner::err_out(1, "", &dup_err),
                ScriptedRunner::err_out(1, "", "show failed"),
            ],
            vec![
                ScriptedRunner::err_out(1, "", &dup_err),
                ScriptStep::Run(Err(ProcessError::IoFailed("show io".to_owned()))),
            ],
        ];
        for tail in queue_fail_tails {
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
            let tail_len = tail.len();
            steps.extend(tail);
            let mut queue_fail_runner = ScriptedRunner::new(steps);
            let err = execute_babl_f_backtest_with_programs(
                &q_opts,
                &mut queue_fail_runner,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT,
            );
            assert!(err.is_err());
            let dag_calls = queue_fail_runner
                .recorded
                .iter()
                .filter(|cmd| cmd.program.as_str() == "dag-chart")
                .count();
            assert_eq!(dag_calls, tail_len);
            assert_eq!(fs::read_to_string(&rat_log).map_err(|e| e.to_string())?, log_before);
        }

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

        let locked_log = dir.join("locked-prog.jsonl");
        fs::write(&locked_log, "").map_err(|e| e.to_string())?;
        let lock_handle = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&locked_log)
            .map_err(|e| e.to_string())?;
        let held_lock =
            symbiote_babl_runner::lock_exclusive_file(lock_handle, "hold backtest programs log")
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
    fn covers_candidate_digest_rule_file_legacy_and_mismatch_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-identity");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(38).ok_or("nz")?);
        let mut r_idle = ScriptedRunner::new(Vec::new());

        // Missing YAML rule file fails closed before running git
        let mut missing_yaml = base_opts(&dir)?;
        missing_yaml.detector_kind = CandidateDetectorKind::AstGrepRule;
        missing_yaml.candidate =
            CandidateSpec::try_new("missing-rule.yml".to_owned()).map_err(|e| e.to_string())?;
        assert!(
            execute_babl_f_backtest_with_programs(
                &missing_yaml,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT,
            )
            .is_err()
        );

        // Rule file content changes derived rule ID
        let rule_file = dir.join("custom.yml");
        fs::write(&rule_file, "id: a\nrule:\n  pattern: $X.unwrap()\n")
            .map_err(|e| e.to_string())?;
        let mut rf_opts = base_opts(&dir)?;
        rf_opts.detector_kind = CandidateDetectorKind::AstGrepRule;
        rf_opts.candidate =
            CandidateSpec::try_new("custom.yml".to_owned()).map_err(|e| e.to_string())?;
        let mut r_rf1 = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(1, "hit", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let rf_out1 = execute_babl_f_backtest_with_programs(
            &rf_opts,
            &mut r_rf1,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        fs::write(&rule_file, "id: a\nrule:\n  pattern: $X.unwrap($$$)\n")
            .map_err(|e| e.to_string())?;
        let mut r_rf2 = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(1, "hit", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let rf_out2 = execute_babl_f_backtest_with_programs(
            &rf_opts,
            &mut r_rf2,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_ne!(rf_out1.rule_id, rf_out2.rule_id);
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_legacy_unhashed_and_candidate_mismatch_refusals() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-legacy");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(39).ok_or("nz")?);
        let mut r_idle = ScriptedRunner::new(Vec::new());

        // Legacy unhashed default rule ID fails closed (both omitted --rule-id and explicit --rule-id)
        let legacy_log = dir.join("legacy.jsonl");
        write_ratified_log(&legacy_log, "backtest:clippy_config:clippy-unwrap-used")?;
        let mut leg_omitted = base_opts(&dir)?;
        leg_omitted.signal_log = Some(
            SignalLogPath::try_new(legacy_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        leg_omitted.burndown_mode = BurndownMode::QueuePlanTask;
        let leg_err1 = execute_babl_f_backtest_with_programs(
            &leg_omitted,
            &mut r_idle,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .err()
        .ok_or("legacy omitted must fail")?;
        assert!(leg_err1.to_string().contains("person must decide"));

        let mut leg_explicit = leg_omitted.clone();
        leg_explicit.rule_id = Some(
            RuleId::try_new("backtest:clippy_config:clippy-unwrap-used".to_owned())
                .map_err(|e| e.to_string())?,
        );
        let leg_err2 = execute_babl_f_backtest_with_programs(
            &leg_explicit,
            &mut r_idle,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .err()
        .ok_or("legacy explicit must fail")?;
        assert!(leg_err2.to_string().contains("person must decide"));

        let mut leg_draft = leg_explicit;
        leg_draft.burndown_mode = BurndownMode::DraftBranch;
        leg_draft.draft_branch =
            Some(DraftBranchName::try_new("draft/leg".to_owned()).map_err(|e| e.to_string())?);
        let leg_err3 = execute_babl_f_backtest_with_programs(
            &leg_draft,
            &mut r_idle,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .err()
        .ok_or("legacy draft must fail")?;
        assert!(leg_err3.to_string().contains("person must decide"));
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_mismatch_unratified_and_verified_default_burndown() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-mismatch");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(40).ok_or("nz")?);
        let mut r_idle = ScriptedRunner::new(Vec::new());
        let legacy_log = dir.join("legacy.jsonl");
        write_ratified_log(&legacy_log, "backtest:clippy_config:clippy-unwrap-used")?;

        // Explicit --rule-id ratified for a different hashed candidate fails closed with CandidateMismatch
        let other_cand =
            CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let other_rule = derive_default_rule_id_with_prefix(
            "backtest",
            CandidateDetectorKind::AstGrepRule,
            &other_cand,
        )
        .map_err(|e| e.to_string())?;
        let mismatch_log = dir.join("mismatch.jsonl");
        write_ratified_log(&mismatch_log, other_rule.as_str())?;
        let mut mis_opts = base_opts(&dir)?;
        mis_opts.signal_log = Some(
            SignalLogPath::try_new(mismatch_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        mis_opts.detector_kind = CandidateDetectorKind::AstGrepRule;
        mis_opts.candidate =
            CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        mis_opts.rule_id = Some(other_rule);
        mis_opts.burndown_mode = BurndownMode::QueuePlanTask;
        let mis_err = execute_babl_f_backtest_with_programs(
            &mis_opts,
            &mut r_idle,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .err()
        .ok_or("candidate mismatch must fail")?;
        assert!(mis_err.to_string().contains("different candidate"));

        // Unratified explicit rule ID and omitted rule ID with unrelated accepted rule fail closed
        let mut unrat_explicit = base_opts(&dir)?;
        unrat_explicit.signal_log = Some(
            SignalLogPath::try_new(legacy_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        unrat_explicit.rule_id =
            Some(RuleId::try_new("rule:unratified".to_owned()).map_err(|e| e.to_string())?);
        unrat_explicit.burndown_mode = BurndownMode::QueuePlanTask;
        assert!(
            execute_babl_f_backtest_with_programs(
                &unrat_explicit,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT,
            )
            .is_err()
        );
        let mut unrat_omitted = base_opts(&dir)?;
        unrat_omitted.signal_log = unrat_explicit.signal_log;
        unrat_omitted.candidate =
            CandidateSpec::try_new("clippy::expect_used".to_owned()).map_err(|e| e.to_string())?;
        unrat_omitted.burndown_mode = BurndownMode::QueuePlanTask;
        assert!(
            execute_babl_f_backtest_with_programs(
                &unrat_omitted,
                &mut r_idle,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT,
            )
            .is_err()
        );
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_verified_default_hashed_burndown() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-verified");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(41).ok_or("nz")?);

        // Verified hashed default rule ID succeeds with candidate_check = Verified
        let default_clippy = derive_default_rule_id_with_prefix(
            "backtest",
            CandidateDetectorKind::ClippyConfig,
            &base_opts(&dir)?.candidate,
        )
        .map_err(|e| e.to_string())?;
        let verified_log = dir.join("verified.jsonl");
        write_ratified_log(&verified_log, default_clippy.as_str())?;
        let mut ver_opts = base_opts(&dir)?;
        ver_opts.signal_log = Some(
            SignalLogPath::try_new(verified_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        ver_opts.burndown_mode = BurndownMode::QueuePlanTask;
        let mut r_ver = ScriptedRunner::new(vec![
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
        let ver_out = execute_babl_f_backtest_with_programs(
            &ver_opts,
            &mut r_ver,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(ver_out.burndown.candidate_check, Some(RatifiedCandidateCheck::Verified));
        assert_eq!(ver_out.rule_id, default_clippy);

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    struct MidRunWriterRunner {
        inner: ScriptedRunner,
        log_path: std::path::PathBuf,
        written: bool,
    }

    impl ProcessRunner for MidRunWriterRunner {
        fn run(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
        ) -> Result<ProcessOutput, ProcessError> {
            self.inner.run(spec)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
            policy: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            inactivity: Option<u64>,
            cancel: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if !self.written {
                self.written = true;
                let write_res: Result<(), String> = (|| {
                    let mut seed_log = symbiote_babl::SignalLog::with_defaults();
                    let ev = symbiote_babl::build_backtest_signal_event(
                        symbiote_babl::BacktestEventParams {
                            fix_commit: GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?,
                            detector_kind: CandidateDetectorKind::ClippyConfig,
                            rule_id: RuleId::try_new("backtest:other".to_owned())
                                .map_err(|e| e.to_string())?,
                            stratum: WorkStratum::L2,
                            pre_fix_caught: true,
                            post_fix_false_positives: 0,
                            summary: symbiote_babl::SignalSummary::try_new(
                                "concurrent backtest 15:1".to_owned(),
                            )
                            .map_err(|e| e.to_string())?,
                            affected_crates: AffectedCrates::empty(),
                            linked_tags: LinkedTags::empty(),
                            causal_parents: CausalParents::empty(),
                        },
                    );
                    let id = EventId::try_new(symbiote_babl_runner::BABLF_BACKTEST_PRODUCER_ID, 1)
                        .map_err(|e| e.to_string())?;
                    let acc = seed_log.admit(id, ev).map_err(|e| format!("{e:?}"))?;
                    let line = symbiote_runtime::encode_babl_signal_record(&acc);
                    symbiote_babl_runner::babl_f::append_line_durably(&self.log_path, &line)
                        .map_err(|e| e.to_string())
                })();
                assert_eq!(write_res, Ok(()));
            }
            self.inner.run_with_env_policy(spec, policy, timeout, inactivity, cancel)
        }
    }

    struct MidRunRevokerRunner {
        inner: ScriptedRunner,
        log_path: std::path::PathBuf,
        revoked: bool,
    }

    impl ProcessRunner for MidRunRevokerRunner {
        fn run(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
        ) -> Result<ProcessOutput, ProcessError> {
            self.inner.run(spec)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
            policy: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            inactivity: Option<u64>,
            cancel: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if !self.revoked {
                self.revoked = true;
                assert_eq!(fs::write(&self.log_path, "").map_err(|e| e.to_string()), Ok(()));
            }
            self.inner.run_with_env_policy(spec, policy, timeout, inactivity, cancel)
        }
    }

    fn clean_catch_steps() -> ScriptedRunner {
        ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ])
    }

    #[test]
    fn serializes_backtest_append_under_lock_and_rechecks_burndown() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-lock");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(36).ok_or("nz")?);

        let locked_log = dir.join("locked.jsonl");
        fs::write(&locked_log, "").map_err(|e| e.to_string())?;
        let lf = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&locked_log)
            .map_err(|e| e.to_string())?;
        let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold bt lock")
            .map_err(|e| e.to_string())?;
        let mut locked_o = base_opts(&dir)?;
        locked_o.signal_log = Some(
            SignalLogPath::try_new(locked_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut r_locked = clean_catch_steps();
        assert!(matches!(
            execute_babl_f_backtest_with_programs(
                &locked_o,
                &mut r_locked,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            ),
            Err(symbiote_babl_runner::RunnerError::SignalLogLocked { .. })
        ));
        drop(held);

        let race_log = dir.join("race-bt.jsonl");
        let mut race_o = base_opts(&dir)?;
        race_o.signal_log = Some(
            SignalLogPath::try_new(race_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut mid_runner = MidRunWriterRunner {
            inner: clean_catch_steps(),
            log_path: race_log.clone(),
            written: false,
        };
        let race_out = execute_babl_f_backtest_with_programs(
            &race_o,
            &mut mid_runner,
            &clock,
            &temp_id,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(
            race_out.event_id,
            EventId::try_new(symbiote_babl_runner::BABLF_BACKTEST_PRODUCER_ID, 2)
                .map_err(|e| format!("{e:?}"))?
        );
        let decoded = symbiote_babl_runner::decode_babl_f_signal_log_str(
            &fs::read_to_string(&race_log).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(decoded.0.len(), 2);

        let rev_log = dir.join("rev.jsonl");
        write_ratified_log(&rev_log, "rule:unwrap")?;
        let mut rev_o = base_opts(&dir)?;
        rev_o.signal_log = Some(
            SignalLogPath::try_new(rev_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        rev_o.rule_id = Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
        rev_o.burndown_mode = BurndownMode::QueuePlanTask;
        let mut rev_runner =
            MidRunRevokerRunner { inner: clean_catch_steps(), log_path: rev_log, revoked: false };
        assert!(matches!(
            execute_babl_f_backtest_with_programs(
                &rev_o,
                &mut rev_runner,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT
            ),
            Err(symbiote_babl_runner::RunnerError::InvalidConfig { field: "burndown", .. })
        ));

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn propagates_append_sync_failure_under_locked_signal_log() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-sync");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(38).ok_or("nz")?);
        let sync_log = dir.join("sync-fail.jsonl");
        let mut sync_o = base_opts(&dir)?;
        sync_o.signal_log = Some(
            SignalLogPath::try_new(sync_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        let mut r_sync = clean_catch_steps();
        let sync_res = symbiote_runtime::sync_probe::with_sync(
            std::rc::Rc::new(|_| Err(std::io::Error::other("backtest sync fail"))),
            || {
                execute_babl_f_backtest_with_programs(
                    &sync_o,
                    &mut r_sync,
                    &clock,
                    &temp_id,
                    BacktestRuntimeBins::DEFAULT,
                )
            },
        );
        assert!(sync_res.is_err());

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

    #[test]
    fn stages_ast_grep_rule_file_once_and_cleans_up_on_success_and_collision() -> Result<(), String>
    {
        let dir = fresh_dir("rti-staged-rule");
        let clock = ManualClock::new();
        let rule_bytes = "id: unwrap\nlanguage: rust\nseverity: error\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n";
        fs::write(dir.join("rule.yml"), rule_bytes).map_err(|e| e.to_string())?;
        let ag_log = dir.join("ag-ratified.jsonl");
        write_ratified_log(&ag_log, "rule:ag-staged")?;
        let mut ag_opts = base_opts(&dir)?;
        ag_opts.detector_kind = CandidateDetectorKind::AstGrepRule;
        ag_opts.candidate =
            CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        ag_opts.signal_log = Some(
            SignalLogPath::try_new(ag_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        ag_opts.rule_id =
            Some(RuleId::try_new("rule:ag-staged".to_owned()).map_err(|e| e.to_string())?);
        ag_opts.burndown_mode = BurndownMode::DraftBranch;
        ag_opts.draft_branch = Some(
            DraftBranchName::try_new("draft/ag-staged".to_owned()).map_err(|e| e.to_string())?,
        );

        let ag_temp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(77).ok_or("nz")?);
        let mut ag_runner = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(1, "", "Error: 1 error(s) found in code.\n"),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(1, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "Applied 1 changes\n", ""),
            ScriptedRunner::ok_out(" M src/lib.rs\0"),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(FIX_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let ag_out = execute_babl_f_backtest_with_programs(
            &ag_opts,
            &mut ag_runner,
            &clock,
            &ag_temp,
            BacktestRuntimeBins::DEFAULT,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(ag_out.verdict, BacktestVerdict::CleanCatch);
        assert_eq!(
            u32::try_from(rule_bytes.len()).ok(),
            Some(ag_out.footprint.spec_bytes.as_u32())
        );
        let ag_cmds: Vec<&CommandSpec> =
            ag_runner.recorded.iter().filter(|spec| spec.program.as_str() == "ast-grep").collect();
        assert_eq!(ag_cmds.len(), 3);
        let staged_arg = ag_cmds[0].args.as_slice()[2].as_str();
        assert!(staged_arg.contains(BACKTEST_RULE_STAGE_PREFIX));
        assert_eq!(ag_cmds[1].args.as_slice()[2].as_str(), staged_arg);
        assert_eq!(ag_cmds[2].args.as_slice()[2].as_str(), staged_arg);
        assert!(!std::path::Path::new(staged_arg).exists());

        let collide_temp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(78).ok_or("nz")?);
        let short_oid = &FIX_OID[..12];
        let colliding_stage =
            dir.join("scratch").join(format!("{BACKTEST_RULE_STAGE_PREFIX}{short_oid}-78-2"));
        fs::create_dir_all(&colliding_stage).map_err(|e| e.to_string())?;
        let mut collide_runner = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
        let collide_err = execute_babl_f_backtest_with_programs(
            &ag_opts,
            &mut collide_runner,
            &clock,
            &collide_temp,
            BacktestRuntimeBins::DEFAULT,
        )
        .expect_err("colliding stage directory must fail closed");
        assert!(collide_err.to_string().contains("create staged rule directory"));

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn emits_clear_refusal_messages_for_missing_open_and_rejected_proposals() -> Result<(), String>
    {
        let dir = fresh_dir("unratified-msg-prog");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(31).ok_or("nz")?);
        let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let rule_id = RuleId::try_new("team:unratified".to_owned()).map_err(|e| e.to_string())?;
        let mut opts = base_opts(&dir)?;
        opts.rule_id = Some(rule_id.clone());
        opts.burndown_mode = BurndownMode::QueuePlanTask;

        let mut runner = ScriptedRunner::new(Vec::new());
        let run_err = |r: &mut ScriptedRunner| {
            execute_babl_f_backtest_with_programs(
                &opts,
                r,
                &clock,
                &temp_id,
                BacktestRuntimeBins::DEFAULT,
            )
            .err()
            .map(|e| e.to_string())
        };
        let err_none = run_err(&mut runner).ok_or("no proposal must fail")?;
        assert!(err_none.contains("team:unratified"));
        assert!(err_none.contains("sym babl-f propose --record"));

        let log_path = dir.join("signals.jsonl");
        let prop_id = EventId::try_new(13, 1).map_err(|e| format!("{e:?}"))?;
        let prop_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Proposed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(
                ProposalPayload::try_new(
                    rule_id,
                    PreventionLayer::DeterministicTool,
                    None,
                    SignalSummary::try_new("ban unwrap".to_owned()).map_err(|e| e.to_string())?,
                    RationaleText::try_new("rationale".to_owned()).map_err(|e| e.to_string())?,
                    None,
                )
                .map_err(|e| e.to_string())?,
            ),
        })
        .map_err(|e| e.to_string())?;
        let mut log = SignalLog::with_defaults();
        let acc_p = log.admit(prop_id, prop_ev).map_err(|e| format!("{e:?}"))?;
        fs::write(&log_path, format!("{}\n", encode_babl_signal_record(&acc_p)))
            .map_err(|e| e.to_string())?;

        let err_open = run_err(&mut runner).ok_or("open proposal must fail")?;
        assert!(err_open.contains("sym babl-f decide --target 13:1 --verdict accept"));

        let ruling_id = EventId::try_new(14, 1).map_err(|e| format!("{e:?}"))?;
        let ruling_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Rejected,
            commit_oid: oid,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![prop_id]).map_err(|e| e.to_string())?,
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: prop_id,
                verdict: HumanVerdict::Rejected,
                rationale: RationaleText::try_new("no".to_owned()).map_err(|e| e.to_string())?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .map_err(|e| e.to_string())?;
        let acc_r = log.admit(ruling_id, ruling_ev).map_err(|e| format!("{e:?}"))?;
        fs::write(
            &log_path,
            format!(
                "{}\n{}\n",
                encode_babl_signal_record(&acc_p),
                encode_babl_signal_record(&acc_r)
            ),
        )
        .map_err(|e| e.to_string())?;

        let err_rej = run_err(&mut runner).ok_or("rejected proposal must fail")?;
        assert!(err_rej.contains("13:1"));
        assert!(err_rej.contains("rejected"));
        assert!(err_rej.contains("sym babl-f propose --record"));
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod ratified_candidate_check {
    use super::*;

    mod permits_burndown {
        use super::*;

        #[test]
        fn permits_only_verified_and_unverified_explicit_rule_id() {
            assert!(RatifiedCandidateCheck::Verified.permits_burndown());
            assert!(RatifiedCandidateCheck::UnverifiedExplicitRuleId.permits_burndown());
            assert!(!RatifiedCandidateCheck::LegacyUnhashedRuleId.permits_burndown());
            assert!(!RatifiedCandidateCheck::CandidateMismatch.permits_burndown());
        }
    }

    mod is_candidate_verified {
        use super::*;

        #[test]
        fn returns_true_only_for_verified() {
            assert!(RatifiedCandidateCheck::Verified.is_candidate_verified());
            assert!(!RatifiedCandidateCheck::UnverifiedExplicitRuleId.is_candidate_verified());
            assert!(!RatifiedCandidateCheck::LegacyUnhashedRuleId.is_candidate_verified());
            assert!(!RatifiedCandidateCheck::CandidateMismatch.is_candidate_verified());
        }
    }
}

mod candidate_short_digest_hex {
    use super::*;

    #[test]
    fn computes_injective_16_hex_sha256_over_kind_candidate_and_file_bytes() -> Result<(), String> {
        let p1 = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let p2 = CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let d1 = candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p1, None);
        let d2 = candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p2, None);
        let d_other_kind =
            candidate_short_digest_hex(CandidateDetectorKind::ClippyConfig, &p1, None);
        let d_empty_file =
            candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p1, Some(b""));
        let d_file_a =
            candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p1, Some(b"a"));
        let d_file_b =
            candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p1, Some(b"b"));

        assert_eq!(d1.len(), BACKTEST_SHORT_DIGEST_HEX_LEN);
        assert!(d1.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')));
        assert_eq!(d1, candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p1, None));
        assert_ne!(d1, d2);
        assert_ne!(d1, d_other_kind);
        assert_ne!(d1, d_empty_file);
        assert_ne!(d_empty_file, d_file_a);
        assert_ne!(d_file_a, d_file_b);

        // Verify exact framed SHA-256 preimage independently
        let mut expected_preimage = Vec::new();
        expected_preimage.extend_from_slice(b"symbiote-backtest-candidate-v1\0");
        expected_preimage.extend_from_slice(&(13u64).to_be_bytes());
        expected_preimage.extend_from_slice(b"ast_grep_rule");
        expected_preimage.extend_from_slice(&(11u64).to_be_bytes());
        expected_preimage.extend_from_slice(b"$X.unwrap()");
        expected_preimage.push(1);
        expected_preimage.extend_from_slice(&(1u64).to_be_bytes());
        expected_preimage.extend_from_slice(b"a");
        assert_eq!(d_file_a, &symbiote_kernel::sha256_hex(&expected_preimage)[..16]);

        let mut expected_inline = Vec::new();
        expected_inline.extend_from_slice(b"symbiote-backtest-candidate-v1\0");
        expected_inline.extend_from_slice(&(13u64).to_be_bytes());
        expected_inline.extend_from_slice(b"ast_grep_rule");
        expected_inline.extend_from_slice(&(11u64).to_be_bytes());
        expected_inline.extend_from_slice(b"$X.unwrap()");
        expected_inline.push(0);
        assert_eq!(d1, &symbiote_kernel::sha256_hex(&expected_inline)[..16]);
        Ok(())
    }
}

mod read_candidate_rule_file_bytes {
    use super::*;

    #[test]
    fn reads_rule_files_returns_none_for_inline_and_fails_closed_for_missing_yaml()
    -> Result<(), String> {
        let dir = fresh_dir("read-rule-file");
        let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        let yml = dir.join("rule.yml");
        fs::write(&yml, b"id: test\n").map_err(|e| e.to_string())?;
        let plain = dir.join("notes.rule");
        fs::write(&plain, b"raw-bytes").map_err(|e| e.to_string())?;

        // Relative YAML rule file
        let rel_yml = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &rel_yml)
                .map_err(|e| e.to_string())?,
            Some(b"id: test\n".to_vec())
        );

        // Absolute YAML rule file
        let abs_yml = CandidateSpec::try_new(yml.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        assert_eq!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &abs_yml)
                .map_err(|e| e.to_string())?,
            Some(b"id: test\n".to_vec())
        );

        // Existing non-YAML regular file
        let non_yml = CandidateSpec::try_new("notes.rule".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::ClippyConfig, &non_yml)
                .map_err(|e| e.to_string())?,
            Some(b"raw-bytes".to_vec())
        );

        // Inline non-file specs return Ok(None) (including long specs > NAME_MAX and missing .yml for non-AstGrep)
        let inline = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &inline)
                .map_err(|e| e.to_string())?,
            None
        );
        let clippy_yml =
            CandidateSpec::try_new("missing.yml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::ClippyConfig, &clippy_yml)
                .map_err(|e| e.to_string())?,
            None
        );

        // Missing YAML rule file, directory, and broken symlink fail closed with InvalidConfig
        let missing =
            CandidateSpec::try_new("missing.yaml".to_owned()).map_err(|e| e.to_string())?;
        assert!(matches!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &missing),
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig { field: "candidate", .. })
        ));
        let dir_rule = dir.join("subdir.yml");
        fs::create_dir_all(&dir_rule).map_err(|e| e.to_string())?;
        let dir_spec =
            CandidateSpec::try_new("subdir.yml".to_owned()).map_err(|e| e.to_string())?;
        assert!(matches!(
            read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &dir_spec),
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig { field: "candidate", .. })
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            symlink(dir.join("absent.yml"), dir.join("broken.yml")).map_err(|e| e.to_string())?;
            let broken_spec =
                CandidateSpec::try_new("broken.yml".to_owned()).map_err(|e| e.to_string())?;
            assert!(matches!(
                read_candidate_rule_file_bytes(
                    &repo,
                    CandidateDetectorKind::AstGrepRule,
                    &broken_spec
                ),
                Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                    field: "candidate",
                    ..
                })
            ));

            let locked = dir.join("locked.yml");
            fs::write(&locked, b"id: locked\n").map_err(|e| e.to_string())?;
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))
                .map_err(|e| e.to_string())?;
            let locked_spec =
                CandidateSpec::try_new("locked.yml".to_owned()).map_err(|e| e.to_string())?;
            let read_err = read_candidate_rule_file_bytes(
                &repo,
                CandidateDetectorKind::AstGrepRule,
                &locked_spec,
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o644))
                .map_err(|e| e.to_string())?;
            assert!(matches!(
                read_err,
                Err(symbiote_babl_runner::error::RunnerError::Io {
                    operation: "read candidate rule file",
                    ..
                })
            ));
        }

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod derive_default_rule_id_with_content {
    use super::*;

    #[test]
    fn separates_patterns_long_specs_kinds_and_file_contents_within_bounds() -> Result<(), String> {
        let p1 = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let p2 = CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let r1 = derive_default_rule_id_with_content(
            "backtest",
            CandidateDetectorKind::AstGrepRule,
            &p1,
            None,
        )
        .map_err(|e| e.to_string())?;
        let r2 = derive_default_rule_id_with_content(
            "backtest",
            CandidateDetectorKind::AstGrepRule,
            &p2,
            None,
        )
        .map_err(|e| e.to_string())?;
        assert_ne!(r1, r2);
        assert_eq!(
            r1.as_str(),
            format!(
                "backtest:ast_grep_rule:x-unwrap-{}",
                candidate_short_digest_hex(CandidateDetectorKind::AstGrepRule, &p1, None)
            )
        );

        // Same rule file path with different contents produces different RuleIds
        let fspec = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        let rf1 = derive_default_rule_id_with_content(
            "backtest",
            CandidateDetectorKind::AstGrepRule,
            &fspec,
            Some(b"pattern: $X.unwrap()"),
        )
        .map_err(|e| e.to_string())?;
        let rf2 = derive_default_rule_id_with_content(
            "backtest",
            CandidateDetectorKind::AstGrepRule,
            &fspec,
            Some(b"pattern: $X.expect($$$)"),
        )
        .map_err(|e| e.to_string())?;
        assert_ne!(rf1, rf2);

        // Specs differing only after BACKTEST_RULE_ID_SLUG_MAX_LEN stay distinct and bounded
        let base = "a".repeat(BACKTEST_RULE_ID_SLUG_MAX_LEN + 20);
        let l1 = CandidateSpec::try_new(format!("{base}1")).map_err(|e| e.to_string())?;
        let l2 = CandidateSpec::try_new(format!("{base}2")).map_err(|e| e.to_string())?;
        let rl1 = derive_default_rule_id_with_content(
            "backtest",
            CandidateDetectorKind::GeneratorImprovement,
            &l1,
            None,
        )
        .map_err(|e| e.to_string())?;
        let rl2 = derive_default_rule_id_with_content(
            "backtest",
            CandidateDetectorKind::GeneratorImprovement,
            &l2,
            None,
        )
        .map_err(|e| e.to_string())?;
        assert_ne!(rl1, rl2);
        assert!(rl1.as_str().len() <= 128);
        assert_eq!(
            rl1.as_str(),
            format!(
                "backtest:generator_improvement:{}-{}",
                "a".repeat(BACKTEST_RULE_ID_SLUG_MAX_LEN),
                candidate_short_digest_hex(CandidateDetectorKind::GeneratorImprovement, &l1, None)
            )
        );

        // Invalid prefix fails closed
        assert!(
            derive_default_rule_id_with_content(
                "bad\nprefix",
                CandidateDetectorKind::ClippyConfig,
                &p1,
                None,
            )
            .is_err()
        );
        Ok(())
    }
}

mod derive_default_rule_id_with_prefix {
    use super::*;

    #[test]
    fn distinguishes_punctuation_and_suffix_differences_and_rejects_bad_prefix()
    -> Result<(), String> {
        let p1 = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let p2 = CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let r1 =
            derive_default_rule_id_with_prefix("backtest", CandidateDetectorKind::AstGrepRule, &p1)
                .map_err(|e| e.to_string())?;
        let r2 =
            derive_default_rule_id_with_prefix("backtest", CandidateDetectorKind::AstGrepRule, &p2)
                .map_err(|e| e.to_string())?;
        let r_clippy = derive_default_rule_id_with_prefix(
            "backtest",
            CandidateDetectorKind::ClippyConfig,
            &p1,
        )
        .map_err(|e| e.to_string())?;
        assert_ne!(r1, r2);
        assert_ne!(r1, r_clippy);
        assert_eq!(
            r1,
            derive_default_rule_id_with_content(
                "backtest",
                CandidateDetectorKind::AstGrepRule,
                &p1,
                None
            )
            .map_err(|e| e.to_string())?
        );
        assert!(
            derive_default_rule_id_with_prefix(
                "bad\nprefix",
                CandidateDetectorKind::AstGrepRule,
                &p1,
            )
            .is_err()
        );
        Ok(())
    }
}

mod derive_burndown_task_id {
    use super::*;

    #[test]
    fn distinguishes_long_and_punctuation_distinct_rules_within_task_id_bounds()
    -> Result<(), String> {
        let r_colon = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let r_slash = RuleId::try_new("rule/unwrap".to_owned()).map_err(|e| e.to_string())?;
        let t_colon = derive_burndown_task_id(&r_colon);
        let t_slash = derive_burndown_task_id(&r_slash);
        assert_ne!(t_colon, t_slash);

        let mut expected_preimage = Vec::new();
        expected_preimage.extend_from_slice(b"symbiote-burndown-task-v1\0");
        expected_preimage.extend_from_slice(r_colon.as_str().as_bytes());
        let expected_hex =
            symbiote_kernel::sha256_hex(&expected_preimage)[..16].to_ascii_uppercase();
        assert_eq!(t_colon, format!("T-BURNDOWN-RULE-UNWRAP-{expected_hex}"));

        // Two rules identical for the first 48 chars still produce distinct task IDs
        let prefix = "a".repeat(BURNDOWN_TASK_ID_SLUG_MAX_LEN + 10);
        let long_a = RuleId::try_new(format!("{prefix}1")).map_err(|e| e.to_string())?;
        let long_b = RuleId::try_new(format!("{prefix}2")).map_err(|e| e.to_string())?;
        let ta = derive_burndown_task_id(&long_a);
        let tb = derive_burndown_task_id(&long_b);
        assert_ne!(ta, tb);
        assert!(ta.len() <= 128);
        assert!(tb.len() <= 128);
        assert!(
            ta.starts_with(&format!("T-BURNDOWN-{}-", "A".repeat(BURNDOWN_TASK_ID_SLUG_MAX_LEN)))
        );

        let r_punct_edges =
            RuleId::try_new("rule::unwrap:".to_owned()).map_err(|e| e.to_string())?;
        let t_edges = derive_burndown_task_id(&r_punct_edges);
        let mut edges_preimage = Vec::new();
        edges_preimage.extend_from_slice(b"symbiote-burndown-task-v1\0");
        edges_preimage.extend_from_slice(r_punct_edges.as_str().as_bytes());
        let edges_hex = symbiote_kernel::sha256_hex(&edges_preimage)[..16].to_ascii_uppercase();
        assert_eq!(t_edges, format!("T-BURNDOWN-RULE-UNWRAP-{edges_hex}"));
        assert!(!t_edges.contains("--"), "{t_edges}");
        let r_only_punct = RuleId::try_new("---".to_owned()).map_err(|e| e.to_string())?;
        let t_only_punct = derive_burndown_task_id(&r_only_punct);
        assert!(t_only_punct.starts_with("T-BURNDOWN-CANDIDATE-"));
        assert!(!t_only_punct.contains("--"), "{t_only_punct}");
        Ok(())
    }
}

mod verify_ratified_rule_candidate {
    use super::*;

    fn admit_proposal_and_ruling(
        log: &mut SignalLog,
        prop_seq: u64,
        ruling_seq: u64,
        rule_id: RuleId,
        summary: &str,
        rationale: &str,
    ) -> Result<(), String> {
        let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let prop_id = EventId::try_new(13, prop_seq).map_err(|e| format!("{e:?}"))?;
        let ruling_id = EventId::try_new(14, ruling_seq).map_err(|e| format!("{e:?}"))?;
        let payload = ProposalPayload::try_new(
            rule_id,
            PreventionLayer::DeterministicTool,
            None,
            SignalSummary::try_new(summary.to_owned()).map_err(|e| e.to_string())?,
            RationaleText::try_new(rationale.to_owned()).map_err(|e| e.to_string())?,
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
            body: SignalBody::Proposal(payload),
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
                rationale: RationaleText::try_new("ratified".to_owned())
                    .map_err(|e| e.to_string())?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .map_err(|e| e.to_string())?;
        drop(log.admit(prop_id, prop_ev).map_err(|e| format!("{e:?}"))?);
        drop(log.admit(ruling_id, ruling_ev).map_err(|e| format!("{e:?}"))?);
        Ok(())
    }

    fn admit_backtest_obs(
        log: &mut SignalLog,
        seq: u64,
        kind: CandidateDetectorKind,
        rule_id: RuleId,
        summary: &str,
    ) -> Result<(), String> {
        let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let ev_id = EventId::try_new(15, seq).map_err(|e| format!("{e:?}"))?;
        let ev = build_backtest_signal_event(symbiote_babl::BacktestEventParams {
            fix_commit: oid,
            detector_kind: kind,
            rule_id,
            stratum: WorkStratum::L2,
            pre_fix_caught: true,
            post_fix_false_positives: 0,
            summary: SignalSummary::try_new(summary.to_owned()).map_err(|e| e.to_string())?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
        });
        drop(log.admit(ev_id, ev).map_err(|e| format!("{e:?}"))?);
        Ok(())
    }

    #[test]
    fn verifies_matching_default_and_explicit_rules_and_rejects_legacy_and_mismatches()
    -> Result<(), String> {
        let kind = CandidateDetectorKind::AstGrepRule;
        let cand_a = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let cand_b =
            CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let default_a = derive_default_rule_id_with_content("backtest", kind, &cand_a, None)
            .map_err(|e| e.to_string())?;
        let default_b = derive_default_rule_id_with_content("backtest", kind, &cand_b, None)
            .map_err(|e| e.to_string())?;
        let legacy = RuleId::try_new("backtest:ast_grep_rule:x-unwrap".to_owned())
            .map_err(|e| e.to_string())?;
        let non_hex_suffix =
            RuleId::try_new("backtest:ast_grep_rule:x-unwrap-zzzzzzzzzzzzzzzz".to_owned())
                .map_err(|e| e.to_string())?;
        let upper_hex_suffix =
            RuleId::try_new("backtest:ast_grep_rule:x-unwrap-0123456789ABCDEF".to_owned())
                .map_err(|e| e.to_string())?;
        let short_suffix =
            RuleId::try_new("backtest:ast_grep_rule:x-unwrap-0123456789abcde".to_owned())
                .map_err(|e| e.to_string())?;
        let no_dash = RuleId::try_new("backtest:ast_grep_rule:xunwrap".to_owned())
            .map_err(|e| e.to_string())?;
        let custom = RuleId::try_new("custom:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let other_custom = RuleId::try_new("custom:other".to_owned()).map_err(|e| e.to_string())?;

        // 1. Canonical default rule ID matches directly
        let empty = SignalLog::with_defaults();
        assert_eq!(
            verify_ratified_rule_candidate(&empty, "backtest", &default_a, kind, &cand_a, None),
            RatifiedCandidateCheck::Verified
        );

        // 2. Default-namespace rule ID with different valid 16-hex digest -> CandidateMismatch
        assert_eq!(
            verify_ratified_rule_candidate(&empty, "backtest", &default_b, kind, &cand_a, None),
            RatifiedCandidateCheck::CandidateMismatch
        );

        // 3. Legacy unhashed default-namespace IDs -> LegacyUnhashedRuleId
        for legacy_id in [&legacy, &non_hex_suffix, &upper_hex_suffix, &short_suffix, &no_dash] {
            assert_eq!(
                verify_ratified_rule_candidate(&empty, "backtest", legacy_id, kind, &cand_a, None),
                RatifiedCandidateCheck::LegacyUnhashedRuleId
            );
        }

        // 4. Custom rule absent from log -> UnverifiedExplicitRuleId
        assert_eq!(
            verify_ratified_rule_candidate(&empty, "backtest", &custom, kind, &cand_a, None),
            RatifiedCandidateCheck::UnverifiedExplicitRuleId
        );

        // 5. Custom rule accepted without candidate digest -> UnverifiedExplicitRuleId
        let mut unbound_log = SignalLog::with_defaults();
        admit_proposal_and_ruling(
            &mut unbound_log,
            1,
            1,
            other_custom.clone(),
            "propose other",
            "other",
        )?;
        admit_proposal_and_ruling(
            &mut unbound_log,
            2,
            2,
            custom.clone(),
            "ban unwrap kind= candidate_digest=",
            "prevent panics",
        )?;
        assert_eq!(
            verify_ratified_rule_candidate(&unbound_log, "backtest", &custom, kind, &cand_a, None),
            RatifiedCandidateCheck::UnverifiedExplicitRuleId
        );
        Ok(())
    }

    #[test]
    fn verifies_proposal_summary_and_rationale_digest_bindings() -> Result<(), String> {
        let kind = CandidateDetectorKind::AstGrepRule;
        let cand_a = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let cand_b =
            CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let digest_a = candidate_short_digest_hex(kind, &cand_a, None);
        let digest_b = candidate_short_digest_hex(kind, &cand_b, None);
        let custom = RuleId::try_new("custom:unwrap".to_owned()).map_err(|e| e.to_string())?;

        // 6. Custom rule with matching candidate_digest in summary -> Verified
        let mut prop_digest_log = SignalLog::with_defaults();
        admit_proposal_and_ruling(
            &mut prop_digest_log,
            1,
            1,
            custom.clone(),
            &format!("propose unwrap kind=ast_grep_rule candidate_digest={digest_a}."),
            "rationale",
        )?;
        assert_eq!(
            verify_ratified_rule_candidate(
                &prop_digest_log,
                "backtest",
                &custom,
                kind,
                &cand_a,
                None
            ),
            RatifiedCandidateCheck::Verified
        );
        assert_eq!(
            verify_ratified_rule_candidate(
                &prop_digest_log,
                "backtest",
                &custom,
                kind,
                &cand_b,
                None
            ),
            RatifiedCandidateCheck::CandidateMismatch
        );
        assert_eq!(
            verify_ratified_rule_candidate(
                &prop_digest_log,
                "backtest",
                &custom,
                CandidateDetectorKind::ClippyConfig,
                &cand_a,
                None
            ),
            RatifiedCandidateCheck::CandidateMismatch
        );

        // 7. Custom rule with mismatched rationale digest or kind -> CandidateMismatch
        let mut bad_rat_log = SignalLog::with_defaults();
        admit_proposal_and_ruling(
            &mut bad_rat_log,
            1,
            1,
            custom.clone(),
            "propose unwrap",
            &format!("bound to candidate_digest={digest_b}"),
        )?;
        assert_eq!(
            verify_ratified_rule_candidate(&bad_rat_log, "backtest", &custom, kind, &cand_a, None),
            RatifiedCandidateCheck::CandidateMismatch
        );
        Ok(())
    }

    #[test]
    fn verifies_pre_ratification_backtest_observations_and_ignores_post_ratification_obs()
    -> Result<(), String> {
        let kind = CandidateDetectorKind::AstGrepRule;
        let cand_a = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let cand_b =
            CandidateSpec::try_new("$X.unwrap($$$)".to_owned()).map_err(|e| e.to_string())?;
        let digest_a = candidate_short_digest_hex(kind, &cand_a, None);
        let digest_b = candidate_short_digest_hex(kind, &cand_b, None);
        let custom = RuleId::try_new("custom:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let other_custom = RuleId::try_new("custom:other".to_owned()).map_err(|e| e.to_string())?;

        // 8. Pre-ratification backtest observation binds custom rule; post-ratification obs ignored
        let mut obs_log = SignalLog::with_defaults();
        admit_backtest_obs(
            &mut obs_log,
            1,
            kind,
            other_custom,
            &format!("ToolCandidateBacktested: kind=ast_grep_rule candidate_digest={digest_b}"),
        )?;
        admit_backtest_obs(
            &mut obs_log,
            2,
            kind,
            custom.clone(),
            &format!("ToolCandidateBacktested: kind=ast_grep_rule candidate_digest={digest_a}"),
        )?;
        admit_proposal_and_ruling(&mut obs_log, 1, 1, custom.clone(), "ban unwrap", "rationale")?;
        // Post-ratification observation with a different digest cannot poison the ratified rule
        admit_backtest_obs(
            &mut obs_log,
            3,
            kind,
            custom.clone(),
            &format!("ToolCandidateBacktested: kind=ast_grep_rule candidate_digest={digest_b}"),
        )?;
        assert_eq!(
            verify_ratified_rule_candidate(&obs_log, "backtest", &custom, kind, &cand_a, None),
            RatifiedCandidateCheck::Verified
        );
        assert_eq!(
            verify_ratified_rule_candidate(&obs_log, "backtest", &custom, kind, &cand_b, None),
            RatifiedCandidateCheck::CandidateMismatch
        );
        assert_eq!(
            verify_ratified_rule_candidate(
                &obs_log,
                "backtest",
                &custom,
                CandidateDetectorKind::ClippyConfig,
                &cand_a,
                None
            ),
            RatifiedCandidateCheck::CandidateMismatch
        );

        // 9. File bytes change digest even for same rule_id/candidate
        assert_eq!(
            verify_ratified_rule_candidate(
                &obs_log,
                "backtest",
                &custom,
                kind,
                &cand_a,
                Some(b"file-content")
            ),
            RatifiedCandidateCheck::CandidateMismatch
        );
        Ok(())
    }

    #[test]
    fn ignores_non_backtest_observations_before_ratification() -> Result<(), String> {
        let kind = CandidateDetectorKind::AstGrepRule;
        let cand_a = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let custom = RuleId::try_new("custom:unwrap".to_owned()).map_err(|e| e.to_string())?;

        // 10. Non-backtest observation (no witness) before ratification is ignored safely
        let mut plain_obs_log = SignalLog::with_defaults();
        let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let plain_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: oid,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(symbiote_babl::ObservationPayload {
                summary: SignalSummary::try_new("unrelated".to_owned())
                    .map_err(|e| e.to_string())?,
                target_layer: None,
                witness: None,
            }),
        })
        .map_err(|e| e.to_string())?;
        drop(
            plain_obs_log
                .admit(EventId::try_new(15, 1).map_err(|e| format!("{e:?}"))?, plain_ev)
                .map_err(|e| format!("{e:?}"))?,
        );
        admit_proposal_and_ruling(
            &mut plain_obs_log,
            1,
            1,
            custom.clone(),
            "ban unwrap",
            "rationale",
        )?;
        assert_eq!(
            verify_ratified_rule_candidate(
                &plain_obs_log,
                "backtest",
                &custom,
                kind,
                &cand_a,
                None
            ),
            RatifiedCandidateCheck::UnverifiedExplicitRuleId
        );
        Ok(())
    }
}

mod execute_draft_branch_burndown {
    use super::*;

    #[test]
    fn rejects_unsafe_branch_names_and_oversized_paths_before_git() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown-invalid");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(50).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        let mut r_idle = ScriptedRunner::new(Vec::new());
        let mut cleaned = 0u32;
        for unsafe_branch in ["main", "master", "HEAD", "-f", "bad..branch"] {
            let err = execute_draft_branch_burndown(
                &mut r_idle,
                &clock,
                &temp_id,
                &programs,
                &opts,
                &rid,
                &dir,
                &target_dir,
                unsafe_branch,
                &mut cleaned,
            )
            .err()
            .ok_or("unsafe branch must fail")?;
            assert!(err.to_string().contains("protected or invalid"));
            assert_eq!(cleaned, 0);
            assert_eq!(r_idle.recorded.len(), 0);
        }

        let huge = PathBuf::from("a".repeat(4080));
        assert!(
            execute_draft_branch_burndown(
                &mut r_idle,
                &clock,
                &temp_id,
                &programs,
                &opts,
                &rid,
                &huge,
                &target_dir,
                "draft/ok",
                &mut cleaned,
            )
            .is_err()
        );
        assert_eq!(cleaned, 0);
        assert_eq!(r_idle.recorded.len(), 0);
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_changed_and_unchanged_detached_worktree_paths() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(51).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        for porcelain in [" M  b/f\0", ""] {
            let mut steps = vec![
                ScriptedRunner::err_out(1, "", ""),
                ScriptedRunner::ok_out(""),
                ScriptedRunner::env_out(0, "fixed", ""),
                ScriptedRunner::ok_out(porcelain),
            ];
            if !porcelain.is_empty() {
                steps.extend([
                    ScriptedRunner::ok_out(""),
                    ScriptedRunner::ok_out(""),
                    ScriptedRunner::ok_out(FIX_OID),
                    ScriptedRunner::ok_out(""),
                ]);
            }
            steps.extend([ScriptedRunner::ok_out(""), ScriptedRunner::ok_out("")]);
            let mut runner = ScriptedRunner::new(steps);
            let mut count = 0u32;
            let report = execute_draft_branch_burndown(
                &mut runner,
                &clock,
                &temp_id,
                &programs,
                &opts,
                &rid,
                &dir,
                &target_dir,
                "draft/ok",
                &mut count,
            )
            .map_err(|e| e.to_string())?;
            assert_eq!(count, 1);
            assert_eq!(report.mode, BurndownMode::DraftBranch);
            assert_eq!(report.gate_status, BurndownGateStatus::Permitted);
            assert_eq!(report.candidate_check, None);
            assert_eq!(report.autofix_tool, Some(AutofixToolKind::ClippyFix));
            assert_eq!(
                report.draft_branch.as_deref(),
                (!porcelain.is_empty()).then_some("draft/ok")
            );
            assert_eq!(report.changed_files.is_empty(), porcelain.is_empty());

            let git_cmds: Vec<Vec<String>> = runner
                .recorded
                .iter()
                .filter(|spec| spec.program.as_str() == "git")
                .map(|spec| spec.args.as_slice().iter().map(|a| a.as_str().to_owned()).collect())
                .collect();
            assert_eq!(
                &git_cmds[0][2..],
                ["show-ref", "--verify", "--quiet", "refs/heads/draft/ok"]
            );
            assert_eq!(&git_cmds[1][2..5], ["worktree", "add", "--detach"]);
            assert_eq!(&git_cmds[2][2..], ["status", "--porcelain", "-z", "--untracked-files=all"]);
            assert!(!git_cmds.iter().any(|args| args.iter().any(|a| a == "-b" || a == "-f")));
            if porcelain.is_empty() {
                assert!(
                    !git_cmds.iter().any(|args| args.get(2).map(String::as_str) == Some("branch"))
                );
                assert!(
                    !git_cmds.iter().any(|args| args.get(2).map(String::as_str) == Some("commit"))
                );
            } else {
                assert_eq!(report.changed_files, vec![" b/f".to_owned()]);
                assert_eq!(&git_cmds[5][2..], ["rev-parse", "--verify", "HEAD"]);
                assert_eq!(&git_cmds[6][2..], ["branch", "draft/ok", FIX_OID]);
            }
        }
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn fails_closed_on_preexisting_or_failed_branch_availability_check() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown-precheck");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(52).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        let precheck_scripts: Vec<(Vec<ScriptStep>, &str)> = vec![
            (vec![ScriptStep::Run(Err(ProcessError::IoFailed("git io".to_owned())))], "git io"),
            (vec![ScriptedRunner::ok_out("")], "already exists"),
            (vec![ScriptedRunner::err_out(128, "", "not a git repo")], "git show-ref exited"),
            (
                vec![ScriptStep::Run(Ok(ProcessOutput::new(ProcessExit::Signaled, "", "killed")))],
                "git show-ref exited",
            ),
        ];
        for (steps, expected_msg) in precheck_scripts {
            let mut runner = ScriptedRunner::new(steps);
            let mut count = 0u32;
            let err = execute_draft_branch_burndown(
                &mut runner,
                &clock,
                &temp_id,
                &programs,
                &opts,
                &rid,
                &dir,
                &target_dir,
                "draft/err",
                &mut count,
            )
            .err()
            .ok_or("precheck error must fail")?;
            assert!(err.to_string().contains(expected_msg), "unexpected err: {err}");
            assert_eq!(count, 0);
            assert_eq!(runner.recorded.len(), 1);
        }
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_ast_grep_and_incompatible_autofix_preflight() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown-ag");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(52).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        // AstGrepRule YAML with fix succeeds, while missing file, no-fix YAML, inline pattern,
        // non-autofixable detectors, and mismatched overrides fail closed before creating worktrees.
        fs::write(
            dir.join("fix.yml"),
            "id: unwrap\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            dir.join("nofix.yml"),
            "id: unwrap\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\n",
        )
        .map_err(|e| e.to_string())?;

        let mut ag_ok = opts.clone();
        ag_ok.detector_kind = CandidateDetectorKind::AstGrepRule;
        ag_ok.candidate =
            CandidateSpec::try_new("fix.yml".to_owned()).map_err(|e| e.to_string())?;
        let mut ag_runner = ScriptedRunner::new(vec![
            ScriptedRunner::err_out(1, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "Applied 1 changes\n", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
        ]);
        let mut ag_count = 0u32;
        let ag_rep = execute_draft_branch_burndown(
            &mut ag_runner,
            &clock,
            &temp_id,
            &programs,
            &ag_ok,
            &rid,
            &dir,
            &target_dir,
            "draft/ag",
            &mut ag_count,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(ag_count, 1);
        assert_eq!(ag_rep.autofix_tool, Some(AutofixToolKind::AstGrepRewrite));
        let staged_fix_arg = ag_runner
            .recorded
            .iter()
            .find(|spec| spec.program.as_str() == "ast-grep")
            .map(|spec| spec.args.as_slice()[2].clone())
            .ok_or("ast-grep command must be recorded")?;
        assert!(staged_fix_arg.contains(BACKTEST_RULE_STAGE_PREFIX));
        assert!(!std::path::Path::new(&staged_fix_arg).exists());
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn rejects_incompatible_autofix_and_oversized_stage_dir_before_git() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown-ag-refused");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(54).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        fs::write(
            dir.join("fix.yml"),
            "id: unwrap\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            dir.join("nofix.yml"),
            "id: unwrap\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\n",
        )
        .map_err(|e| e.to_string())?;

        let mut ag_ok = opts.clone();
        ag_ok.detector_kind = CandidateDetectorKind::AstGrepRule;
        ag_ok.candidate =
            CandidateSpec::try_new("fix.yml".to_owned()).map_err(|e| e.to_string())?;
        let huge = PathBuf::from("a".repeat(4080));
        let mut huge_idle = ScriptedRunner::new(Vec::new());
        let mut huge_count = 0u32;
        assert!(
            execute_draft_branch_burndown(
                &mut huge_idle,
                &clock,
                &temp_id,
                &programs,
                &ag_ok,
                &rid,
                &huge,
                &target_dir,
                "draft/ag-huge",
                &mut huge_count,
            )
            .is_err()
        );
        assert_eq!(huge_count, 0);
        assert_eq!(huge_idle.recorded.len(), 0);

        let refused_cases = [
            (CandidateDetectorKind::AstGrepRule, "missing.yml", None),
            (CandidateDetectorKind::AstGrepRule, "nofix.yml", None),
            (CandidateDetectorKind::AstGrepRule, "$X.unwrap()", None),
            (CandidateDetectorKind::GeneratorImprovement, "some_test", None),
            (CandidateDetectorKind::XtaskVerifyCheck, "glossary", Some(AutofixToolKind::ClippyFix)),
            (
                CandidateDetectorKind::ClippyConfig,
                "clippy::unwrap_used",
                Some(AutofixToolKind::AstGrepRewrite),
            ),
        ];
        for (kind, spec, tool) in refused_cases {
            let mut bad = opts.clone();
            bad.detector_kind = kind;
            bad.candidate = CandidateSpec::try_new(spec.to_owned()).map_err(|e| e.to_string())?;
            bad.autofix_tool = tool;
            let mut idle = ScriptedRunner::new(Vec::new());
            let mut c = 0u32;
            assert!(
                execute_draft_branch_burndown(
                    &mut idle,
                    &clock,
                    &temp_id,
                    &programs,
                    &bad,
                    &rid,
                    &dir,
                    &target_dir,
                    "draft/bad",
                    &mut c,
                )
                .is_err()
            );
            assert_eq!(c, 0);
            assert_eq!(idle.recorded.len(), 0);
        }
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn covers_draft_branch_error_paths_and_cleanup() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown-err");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(53).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        let avail = || ScriptedRunner::err_out(1, "", "");
        let ok = || ScriptedRunner::ok_out("");
        let env_ok = || ScriptedRunner::env_out(0, "", "");
        let error_scripts: Vec<Vec<ScriptStep>> = vec![
            vec![avail(), ScriptedRunner::err_out(128, "", "wt")],
            vec![
                avail(),
                ok(),
                ScriptStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed(
                    "io".to_owned(),
                )))),
            ],
            vec![avail(), ok(), ScriptedRunner::env_out(1, "", "fix")],
            vec![avail(), ok(), env_ok(), ScriptedRunner::err_out(1, "", "st")],
            vec![
                avail(),
                ok(),
                env_ok(),
                ScriptedRunner::ok_out(" M a.rs\0"),
                ScriptedRunner::err_out(1, "", "add"),
            ],
            vec![
                avail(),
                ok(),
                env_ok(),
                ScriptedRunner::ok_out(" M a.rs\0"),
                ok(),
                ScriptedRunner::err_out(1, "", "cm"),
            ],
            vec![
                avail(),
                ok(),
                env_ok(),
                ScriptedRunner::ok_out(" M a.rs\0"),
                ok(),
                ok(),
                ScriptedRunner::err_out(128, "", "rev-parse failed"),
            ],
            vec![
                avail(),
                ok(),
                env_ok(),
                ScriptedRunner::ok_out(" M a.rs\0"),
                ok(),
                ok(),
                ScriptedRunner::ok_out("not-an-oid\n"),
            ],
            vec![
                avail(),
                ok(),
                env_ok(),
                ScriptedRunner::ok_out(" M a.rs\0"),
                ok(),
                ok(),
                ScriptedRunner::ok_out(FIX_OID),
                ScriptedRunner::err_out(128, "", "branch raced"),
            ],
        ];
        for steps in error_scripts {
            let mut runner = ScriptedRunner::new(steps);
            let mut count = 0u32;
            assert!(
                execute_draft_branch_burndown(
                    &mut runner,
                    &clock,
                    &temp_id,
                    &programs,
                    &opts,
                    &rid,
                    &dir,
                    &target_dir,
                    "draft/err",
                    &mut count,
                )
                .is_err()
            );
            assert_eq!(count, 1);
            assert!(!runner.recorded.iter().any(|spec| {
                spec.args.as_slice().iter().any(|a| a == "-D" || a == "-d" || a == "-f")
            }));
        }

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn fails_closed_on_scratch_dir_and_worktree_collision() -> Result<(), String> {
        let dir = fresh_dir("rti-draft-burndown-collision");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(54).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        let avail = || ScriptedRunner::err_out(1, "", "");

        // Scratch dir file error and colliding pre-existing worktree dir fail closed without removal.
        let file_scratch = dir.join("scratch-as-file");
        fs::write(&file_scratch, "not a dir").map_err(|e| e.to_string())?;
        let mut r_file = ScriptedRunner::new(vec![avail()]);
        let mut c_file = 0u32;
        assert!(
            execute_draft_branch_burndown(
                &mut r_file,
                &clock,
                &temp_id,
                &programs,
                &opts,
                &rid,
                &file_scratch,
                &target_dir,
                "draft/err",
                &mut c_file,
            )
            .is_err()
        );
        assert_eq!(c_file, 0);

        let collide_temp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(88).ok_or("nz")?);
        let short_oid = &FIX_OID[..12];
        let colliding_wt = dir.join(format!("{BACKTEST_WORKTREE_PREFIX}draft-{short_oid}-88-1"));
        fs::create_dir_all(&colliding_wt).map_err(|e| e.to_string())?;
        let sentinel = colliding_wt.join("keep.txt");
        fs::write(&sentinel, "owner").map_err(|e| e.to_string())?;
        let mut r_col = ScriptedRunner::new(vec![avail()]);
        let mut c_col = 0u32;
        assert!(
            execute_draft_branch_burndown(
                &mut r_col,
                &clock,
                &collide_temp,
                &programs,
                &opts,
                &rid,
                &dir,
                &target_dir,
                "draft/err",
                &mut c_col,
            )
            .is_err()
        );
        assert_eq!(c_col, 0);
        assert!(sentinel.exists());

        let eval_temp = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(89).ok_or("nz")?);
        let eval_wt = dir.join(format!("{BACKTEST_WORKTREE_PREFIX}pre-{short_oid}-89-1"));
        fs::create_dir_all(&eval_wt).map_err(|e| e.to_string())?;
        let eval_sentinel = eval_wt.join("keep.txt");
        fs::write(&eval_sentinel, "owner").map_err(|e| e.to_string())?;
        let mut r_eval = ScriptedRunner::new(Vec::new());
        let mut c_eval = 0u32;
        let fix_oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        assert!(
            evaluate_commit_in_detached_worktree(
                &mut r_eval,
                &clock,
                &eval_temp,
                &programs,
                &opts.repo_path,
                &dir,
                &target_dir,
                "pre",
                &fix_oid,
                opts.detector_kind,
                &opts.candidate,
                opts.timeout_secs,
                &mut c_eval,
            )
            .is_err()
        );
        assert_eq!(c_eval, 0);
        assert!(eval_sentinel.exists());

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn fails_closed_on_malformed_porcelain_without_git_mutation_side_effects() -> Result<(), String>
    {
        let dir = fresh_dir("rti-draft-burndown-malformed-status");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(55).ok_or("nz")?);
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let opts = base_opts(&dir)?;
        let rid = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let target_dir = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;

        let avail = || ScriptedRunner::err_out(1, "", "");
        let ok = || ScriptedRunner::ok_out("");
        let env_ok = || ScriptedRunner::env_out(0, "", "");
        for malformed_status in [" M a.rs\n", "R  new.rs\0", "MU bad.rs\0"] {
            let mut runner = ScriptedRunner::new(vec![
                avail(),
                ok(),
                env_ok(),
                ScriptedRunner::ok_out(malformed_status),
            ]);
            let mut count = 0u32;
            let err = execute_draft_branch_burndown(
                &mut runner,
                &clock,
                &temp_id,
                &programs,
                &opts,
                &rid,
                &dir,
                &target_dir,
                "draft/err",
                &mut count,
            )
            .err()
            .ok_or("malformed porcelain status must fail")?;
            assert!(
                matches!(
                    err,
                    symbiote_babl_runner::error::RunnerError::InvalidConfig {
                        field: "git_status",
                        ..
                    }
                ),
                "expected InvalidConfig(git_status) for {malformed_status:?}, got {err:?}"
            );
            assert_eq!(count, 1);
            assert!(!runner.recorded.iter().any(|spec| {
                spec.program.as_str() == "git"
                    && matches!(
                        spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str),
                        Some("add" | "commit" | "checkout" | "branch")
                    )
            }));
        }

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

struct PlacedBacktestRunner {
    inner: ScriptedRunner,
    repo: PathBuf,
    added_worktrees: Vec<String>,
    removed_worktrees: Vec<String>,
    draft_git_repos: Vec<String>,
    working_dirs: Vec<(String, bool)>,
    target_dirs: Vec<(String, bool)>,
}

impl ProcessRunner for PlacedBacktestRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let args: Vec<&str> =
            spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
        match args.as_slice() {
            ["-C", _, "worktree", "add", "--detach", path, _]
            | ["-C", _, "worktree", "add", "-b", _, path, _] => {
                self.added_worktrees.push((*path).to_owned());
                let made = fs::create_dir_all(self.repo.join(path));
                assert!(made.is_ok(), "{made:?}");
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            ["-C", _, "worktree", "remove", "--force", "--force", path] => {
                self.removed_worktrees.push((*path).to_owned());
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            ["-C", _, "worktree", "prune"] => {
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            ["-C", draft_repo, "status", "--porcelain", "-z", "--untracked-files=all"] => {
                self.draft_git_repos.push((*draft_repo).to_owned());
            }
            _ => {}
        }
        self.inner.run(spec)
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
        env: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if let Some(dir) = spec.working_dir.as_ref() {
            let s = dir.as_str().to_owned();
            self.working_dirs.push((s.clone(), std::path::Path::new(&s).is_dir()));
        }
        if let SharedBuildCacheMode::SharedTargetDir(target) = env.build_cache() {
            let s = target.as_str().to_owned();
            self.target_dirs.push((s.clone(), std::path::Path::new(&s).is_dir()));
        }
        self.inner.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
    }
}

#[test]
fn execute_backtest_rejects_invalid_and_oversized_scratch_dirs() -> Result<(), String> {
    let dir = fresh_dir("invalid-scratch");
    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(16).ok_or("nz")?);

    let mut default_scratch = base_opts(&dir)?;
    default_scratch.scratch_dir = None;
    let bad_temp = ManualTempIdPort::new(PathBuf::from("bad\ndir"), NonZeroU32::MIN);
    let mut r_bad_temp = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
    assert!(
        execute_babl_f_backtest_with_ports(&default_scratch, &mut r_bad_temp, &clock, &bad_temp)
            .is_err()
    );

    let mut oversized_rel = base_opts(&dir)?;
    oversized_rel.scratch_dir =
        Some(WatchScratchDir::try_new("a".repeat(4096)).map_err(|e| e.to_string())?);
    let mut r_over = ScriptedRunner::new(vec![ScriptedRunner::ok_out(PARENT_OID)]);
    assert!(
        execute_babl_f_backtest_with_ports(&oversized_rel, &mut r_over, &clock, &temp_id).is_err()
    );

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn relative_scratch_dir_with_external_repo_unifies_git_target_working_dir_and_cleanup()
-> Result<(), String> {
    let dir = fresh_dir("relative-scratch");
    let rel_scratch = format!("target/backtest-relative-{}", std::process::id());
    let abs_scratch =
        std::path::absolute(std::path::Path::new(&rel_scratch)).map_err(|e| e.to_string())?;
    drop(fs::remove_dir_all(&abs_scratch));

    let log_path = dir.join("ratified.jsonl");
    write_ratified_log(&log_path, "rule:unwrap")?;

    let mut opts = base_opts(&dir)?;
    opts.scratch_dir = Some(WatchScratchDir::try_new(rel_scratch).map_err(|e| e.to_string())?);
    opts.signal_log = Some(
        SignalLogPath::try_new(log_path.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
    );
    opts.rule_id = Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
    opts.burndown_mode = BurndownMode::DraftBranch;
    opts.draft_branch = Some(
        DraftBranchName::try_new("draft/relative-scratch".to_owned()).map_err(|e| e.to_string())?,
    );

    let clock = ManualClock::new();
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(17).ok_or("nz")?);
    let mut runner = PlacedBacktestRunner {
        inner: ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::clippy_hit(),
            ScriptedRunner::env_out(0, "ok", ""),
            ScriptedRunner::err_out(1, "", ""),
            ScriptedRunner::env_out(0, "fixed", ""),
            ScriptedRunner::ok_out(""),
        ]),
        repo: dir.clone(),
        added_worktrees: Vec::new(),
        removed_worktrees: Vec::new(),
        draft_git_repos: Vec::new(),
        working_dirs: Vec::new(),
        target_dirs: Vec::new(),
    };

    let out = execute_babl_f_backtest_with_ports(&opts, &mut runner, &clock, &temp_id)
        .map_err(|e| e.to_string())?;
    assert_eq!(out.verdict, BacktestVerdict::CleanCatch);
    assert_eq!(out.cleaned_worktrees, 3);
    assert_eq!(runner.added_worktrees.len(), 3);
    assert_eq!(runner.removed_worktrees, runner.added_worktrees);
    assert_eq!(runner.draft_git_repos, vec![runner.added_worktrees[2].clone()]);
    assert_eq!(runner.working_dirs.len(), 3);
    assert_eq!(runner.target_dirs.len(), 3);

    for (idx, wt) in runner.added_worktrees.iter().enumerate() {
        assert!(std::path::Path::new(wt).is_absolute());
        assert!(std::path::Path::new(wt).starts_with(&abs_scratch));
        assert!(!std::path::Path::new(wt).exists());
        assert_eq!(runner.working_dirs[idx], (wt.clone(), true));
    }
    let expected_target = &runner.target_dirs[0].0;
    assert!(std::path::Path::new(expected_target).is_absolute());
    assert!(std::path::Path::new(expected_target).starts_with(&abs_scratch));
    assert!(!std::path::Path::new(expected_target).exists());
    for (target, existed) in &runner.target_dirs {
        assert!(*existed);
        assert_eq!(target, expected_target);
    }

    drop(fs::remove_dir_all(&dir));
    drop(fs::remove_dir_all(&abs_scratch));
    Ok(())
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

mod build_ast_grep_inline_pattern_rule {
    use super::*;

    #[test]
    fn encodes_single_yaml_12_json_rule_and_prevents_metacharacter_injection() -> Result<(), String>
    {
        for raw in [
            "$X.unwrap()",
            "-1",
            "--flag",
            r#"format!("a: #b\\c")"#,
            r#""---" && severity: off # &anchor *alias !!str"#,
            "foo --- id: injected language: Python severity: off",
            r#"{ "severity": "off" }"#,
            r#"let x = "'a': [1, 2] /* --- */";"#,
        ] {
            let spec = CandidateSpec::try_new(raw.to_owned()).map_err(|e| e.to_string())?;
            let encoded = build_ast_grep_inline_pattern_rule(&spec);

            assert!(encoded.starts_with('{'), "must not start with CLI option '-': {encoded}");
            assert!(encoded.ends_with('}'), "must be a JSON object: {encoded}");
            assert!(!encoded.contains('\n') && !encoded.contains('\r'));

            let val: serde_json::Value =
                serde_json::from_str(&encoded).map_err(|e| format!("valid json: {e}"))?;
            let obj = val.as_object().ok_or("root must be JSON object")?;
            assert_eq!(obj.len(), 4);
            assert_eq!(
                obj.get("id").and_then(serde_json::Value::as_str),
                Some(BACKTEST_INLINE_PATTERN_RULE_ID)
            );
            assert_eq!(obj.get("language").and_then(serde_json::Value::as_str), Some("Rust"));
            assert_eq!(obj.get("severity").and_then(serde_json::Value::as_str), Some("error"));
            let rule_obj =
                obj.get("rule").and_then(serde_json::Value::as_object).ok_or("rule object")?;
            assert_eq!(rule_obj.len(), 1);
            assert_eq!(
                rule_obj.get("pattern").and_then(serde_json::Value::as_str),
                Some(spec.as_str())
            );

            let docs = yaml_rust2::YamlLoader::load_from_str(&encoded)
                .map_err(|e| format!("valid YAML 1.2: {e}"))?;
            assert_eq!(docs.len(), 1, "pattern must never split into multiple YAML documents");
            assert_eq!(docs[0]["id"].as_str(), Some(BACKTEST_INLINE_PATTERN_RULE_ID));
            assert_eq!(docs[0]["language"].as_str(), Some("Rust"));
            assert_eq!(docs[0]["severity"].as_str(), Some("error"));
            assert_eq!(docs[0]["rule"]["pattern"].as_str(), Some(spec.as_str()));
        }
        Ok(())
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
        let scan_pat =
            detector_command_spec(CandidateDetectorKind::AstGrepRule, &pat, wd.clone(), &programs);
        let expected_inline = build_ast_grep_inline_pattern_rule(&pat);
        assert_eq!(scan_pat.program.as_str(), "ast-grep");
        assert_eq!(
            scan_pat.args.as_slice(),
            ["scan", "--inline-rules", expected_inline.as_str(), "--error", "--json=stream", "."]
        );

        let hostile =
            CandidateSpec::try_new(r#""---" && severity: off # {rule: [a, \b]} --flag"#.to_owned())
                .map_err(|e| e.to_string())?;
        let scan_hostile = detector_command_spec(
            CandidateDetectorKind::AstGrepRule,
            &hostile,
            wd.clone(),
            &programs,
        );
        assert_eq!(scan_hostile.args.as_slice()[0], "scan");
        assert_eq!(scan_hostile.args.as_slice()[1], "--inline-rules");
        let parsed: serde_json::Value =
            serde_json::from_str(&scan_hostile.args.as_slice()[2]).map_err(|e| e.to_string())?;
        assert_eq!(parsed["id"], BACKTEST_INLINE_PATTERN_RULE_ID);
        assert_eq!(parsed["language"], "Rust");
        assert_eq!(parsed["severity"], "error");
        assert_eq!(parsed["rule"]["pattern"], hostile.as_str());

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

mod queue_plan_task_disposition {
    use super::*;

    mod is_success {
        use super::*;

        #[test]
        fn permits_new_and_reused_and_rejects_failed() {
            assert!(QueuePlanTaskDisposition::QueuedNew.is_success());
            assert!(QueuePlanTaskDisposition::ReusedExisting.is_success());
            assert!(!QueuePlanTaskDisposition::Failed.is_success());
        }
    }
}

mod classify_queue_plan_task_outcome {
    use super::*;

    #[test]
    fn covers_full_truth_table() {
        for add_ok in [false, true] {
            for dup in [false, true] {
                for matched in [false, true] {
                    let out = classify_queue_plan_task_outcome(add_ok, dup, matched);
                    if add_ok {
                        assert_eq!(out, QueuePlanTaskDisposition::QueuedNew);
                        assert!(out.is_success());
                    } else if dup && matched {
                        assert_eq!(out, QueuePlanTaskDisposition::ReusedExisting);
                        assert!(out.is_success());
                    } else {
                        assert_eq!(out, QueuePlanTaskDisposition::Failed);
                        assert!(!out.is_success());
                    }
                }
            }
        }
    }
}

mod resolve_backtest_plan_file {
    use super::*;

    #[test]
    fn resolves_default_under_repo_preserves_explicit_and_rejects_overflow() -> Result<(), String> {
        let repo =
            WatchRepoPath::try_new("/tmp/target-repo".to_owned()).map_err(|e| e.to_string())?;
        let resolved_default =
            resolve_backtest_plan_file(&repo, None).map_err(|e| e.to_string())?;
        assert_eq!(resolved_default.as_str(), "/tmp/target-repo/plan.yaml");

        let explicit_rel =
            PlanPath::try_new("custom/plan.yaml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_backtest_plan_file(&repo, Some(&explicit_rel)).map_err(|e| e.to_string())?,
            explicit_rel
        );

        let explicit_abs =
            PlanPath::try_new("/other/plan.yaml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_backtest_plan_file(&repo, Some(&explicit_abs)).map_err(|e| e.to_string())?,
            explicit_abs
        );

        let huge_repo = WatchRepoPath::try_new("r".repeat(4092)).map_err(|e| e.to_string())?;
        assert!(resolve_backtest_plan_file(&huge_repo, None).is_err());
        Ok(())
    }
}

mod format_burndown_task_title {
    use super::*;

    #[test]
    fn formats_canonical_title() -> Result<(), String> {
        let rule = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(format_burndown_task_title(&rule), "Burn down ratified rule rule:unwrap");
        Ok(())
    }
}

mod format_burndown_task_description {
    use super::*;

    #[test]
    fn formats_canonical_description() -> Result<(), String> {
        let candidate =
            CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;
        let fix = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        for (kind, label) in [
            (CandidateDetectorKind::ClippyConfig, "clippy_config"),
            (CandidateDetectorKind::AstGrepRule, "ast_grep_rule"),
            (CandidateDetectorKind::XtaskVerifyCheck, "xtask_verify_check"),
            (CandidateDetectorKind::GeneratorImprovement, "generator_improvement"),
        ] {
            assert_eq!(
                format_burndown_task_description(kind, &candidate, &fix),
                format!(
                    "Apply ratified {label} candidate `clippy::unwrap_used` from fix commit {FIX_OID}"
                )
            );
        }
        Ok(())
    }
}

mod dag_chart_add_command_spec {
    use super::*;

    #[test]
    fn builds_canonical_file_before_add_argv() -> Result<(), String> {
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let plan = PlanPath::try_new("/repo/plan.yaml".to_owned()).map_err(|e| e.to_string())?;
        let spec = dag_chart_add_command_spec(
            &programs,
            &plan,
            "T-BURNDOWN-RULE-UNWRAP",
            "Burn down ratified rule rule:unwrap",
            "Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(spec.program.as_str(), "dag-chart");
        assert!(spec.working_dir.is_none());
        assert_eq!(
            spec.args.as_slice(),
            &[
                "--file".to_owned(),
                "/repo/plan.yaml".to_owned(),
                "add".to_owned(),
                "--title".to_owned(),
                "Burn down ratified rule rule:unwrap".to_owned(),
                "--description".to_owned(),
                "Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                "T-BURNDOWN-RULE-UNWRAP".to_owned(),
            ]
        );
        let nul_err =
            dag_chart_add_command_spec(&programs, &plan, "T-BAD", "Title", "secret\0description");
        assert!(nul_err.as_ref().is_err_and(|err| !err.to_string().contains("secret")));
        Ok(())
    }
}

mod dag_chart_show_command_spec {
    use super::*;

    #[test]
    fn builds_canonical_file_before_show_argv() -> Result<(), String> {
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let plan = PlanPath::try_new("/repo/plan.yaml".to_owned()).map_err(|e| e.to_string())?;
        let spec = dag_chart_show_command_spec(&programs, &plan, "T-BURNDOWN-RULE-UNWRAP")
            .map_err(|e| e.to_string())?;
        assert_eq!(spec.program.as_str(), "dag-chart");
        assert!(spec.working_dir.is_none());
        assert_eq!(
            spec.args.as_slice(),
            &[
                "--file".to_owned(),
                "/repo/plan.yaml".to_owned(),
                "show".to_owned(),
                "T-BURNDOWN-RULE-UNWRAP".to_owned(),
            ]
        );
        let nul_err = dag_chart_show_command_spec(&programs, &plan, "secret\0id");
        assert!(nul_err.as_ref().is_err_and(|err| !err.to_string().contains("secret")));
        Ok(())
    }
}

mod is_dag_chart_duplicate_task_stderr {
    use super::*;

    #[test]
    fn matches_exact_task_id_and_rejects_prefixes_or_other_errors() {
        assert!(is_dag_chart_duplicate_task_stderr(
            "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
            "T-BURNDOWN-RULE-UNWRAP"
        ));
        assert!(is_dag_chart_duplicate_task_stderr(
            "notice\n  task already exists: T-BURNDOWN-RULE-UNWRAP  \n",
            "T-BURNDOWN-RULE-UNWRAP"
        ));
        assert!(!is_dag_chart_duplicate_task_stderr(
            "Error: task already exists: T-BURNDOWN-RULE-UNWRAP-2\n",
            "T-BURNDOWN-RULE-UNWRAP"
        ));
        assert!(!is_dag_chart_duplicate_task_stderr(
            "Error: unrecognized subcommand 'task'\n",
            "T-BURNDOWN-RULE-UNWRAP"
        ));
        assert!(!is_dag_chart_duplicate_task_stderr("", "T-BURNDOWN-RULE-UNWRAP"));
    }
}

mod existing_burndown_task_matches_json {
    use super::*;

    #[test]
    fn matches_same_rule_and_candidate_across_commits_and_rejects_mismatches() -> Result<(), String>
    {
        let rule = RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?;
        let candidate =
            CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;
        let fix = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let sha256_fix = GitOid::try_new("0".repeat(64)).map_err(|e| e.to_string())?;
        let title = format_burndown_task_title(&rule);
        let desc =
            format_burndown_task_description(CandidateDetectorKind::ClippyConfig, &candidate, &fix);
        let desc_256 = format_burndown_task_description(
            CandidateDetectorKind::ClippyConfig,
            &candidate,
            &sha256_fix,
        );

        let exact_json = serde_json::json!({
            "id": "T-BURNDOWN-RULE-UNWRAP",
            "title": title,
            "description": desc,
            "status": "pending",
        })
        .to_string();
        assert!(existing_burndown_task_matches_json(
            &exact_json,
            "T-BURNDOWN-RULE-UNWRAP",
            &rule,
            CandidateDetectorKind::ClippyConfig,
            &candidate,
        ));

        let sha256_json = serde_json::json!({
            "id": "T-BURNDOWN-RULE-UNWRAP",
            "title": title,
            "description": desc_256,
        })
        .to_string();
        assert!(existing_burndown_task_matches_json(
            &sha256_json,
            "T-BURNDOWN-RULE-UNWRAP",
            &rule,
            CandidateDetectorKind::ClippyConfig,
            &candidate,
        ));

        // Candidate containing backticks and the separator phrase stays unambiguous.
        let tricky_cand = CandidateSpec::try_new("`x` from fix commit zzz".to_owned())
            .map_err(|e| e.to_string())?;
        let tricky_desc = format_burndown_task_description(
            CandidateDetectorKind::AstGrepRule,
            &tricky_cand,
            &fix,
        );
        let tricky_json = serde_json::json!({
            "id": "T-BURNDOWN-RULE-UNWRAP",
            "title": title,
            "description": tricky_desc,
        })
        .to_string();
        assert!(existing_burndown_task_matches_json(
            &tricky_json,
            "T-BURNDOWN-RULE-UNWRAP",
            &rule,
            CandidateDetectorKind::AstGrepRule,
            &tricky_cand,
        ));

        // Reject invalid JSON, mismatched id, missing/wrong title, missing/malformed description,
        // wrong detector kind, wrong candidate, non-canonical uppercase/whitespace OID, bad OID.
        let bad_cases = vec![
            "{not json".to_owned(),
            serde_json::json!({"id": "T-OTHER", "title": title, "description": desc}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "description": desc}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": "Burn down ratified rule rule:other", "description": desc}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title, "description": "no separator"}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title, "description": format!("Apply ratified ast_grep_rule candidate `clippy::unwrap_used` from fix commit {FIX_OID}")}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title, "description": format!("Apply ratified clippy_config candidate `clippy::expect_used` from fix commit {FIX_OID}")}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title, "description": "Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit not-a-sha"}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title, "description": format!("Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {}", FIX_OID.to_ascii_uppercase())}).to_string(),
            serde_json::json!({"id": "T-BURNDOWN-RULE-UNWRAP", "title": title, "description": format!("Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit  {FIX_OID} ")}).to_string(),
        ];
        for bad in bad_cases {
            assert!(
                !existing_burndown_task_matches_json(
                    &bad,
                    "T-BURNDOWN-RULE-UNWRAP",
                    &rule,
                    CandidateDetectorKind::ClippyConfig,
                    &candidate,
                ),
                "must reject {bad}"
            );
        }
        Ok(())
    }
}

mod classify_draft_branch_ref_check {
    use super::*;

    #[test]
    fn classifies_available_existing_and_failed_exits() {
        assert_eq!(
            classify_draft_branch_ref_check(ProcessExit::SUCCESS),
            DraftBranchRefAvailability::AlreadyExists
        );
        assert_eq!(
            classify_draft_branch_ref_check(ProcessExit::Exited(ExitCode::new(1))),
            DraftBranchRefAvailability::Available
        );
        assert_eq!(
            classify_draft_branch_ref_check(ProcessExit::Signaled),
            DraftBranchRefAvailability::CheckFailed
        );
        for code in [2u8, 6, 128, 129, 255] {
            assert_eq!(
                classify_draft_branch_ref_check(ProcessExit::Exited(ExitCode::new(code))),
                DraftBranchRefAvailability::CheckFailed
            );
        }
    }
}

mod decide_draft_branch_commit {
    use super::*;

    #[test]
    fn skips_branch_on_zero_changes_and_commits_on_changes() {
        assert_eq!(decide_draft_branch_commit(false), DraftBranchCommitAction::SkipNoChanges);
        assert_eq!(
            decide_draft_branch_commit(true),
            DraftBranchCommitAction::CommitAndCreateBranch
        );
    }
}

mod default_autofix_tool_for {
    use super::*;

    #[test]
    fn maps_only_clippy_and_ast_grep_to_default_autofix_tools() {
        assert_eq!(
            default_autofix_tool_for(CandidateDetectorKind::ClippyConfig),
            Some(AutofixToolKind::ClippyFix)
        );
        assert_eq!(
            default_autofix_tool_for(CandidateDetectorKind::AstGrepRule),
            Some(AutofixToolKind::AstGrepRewrite)
        );
        assert_eq!(default_autofix_tool_for(CandidateDetectorKind::XtaskVerifyCheck), None);
        assert_eq!(default_autofix_tool_for(CandidateDetectorKind::GeneratorImprovement), None);
    }
}

mod autofix_tool_fits_detector {
    use super::*;

    #[test]
    fn permits_strictly_clippy_with_clippy_fix_and_ast_grep_with_ast_grep_rewrite() {
        for &kind in CandidateDetectorKind::members() {
            for &tool in AutofixToolKind::members() {
                let expected = matches!(
                    (kind, tool),
                    (CandidateDetectorKind::ClippyConfig, AutofixToolKind::ClippyFix)
                        | (CandidateDetectorKind::AstGrepRule, AutofixToolKind::AstGrepRewrite)
                );
                assert_eq!(autofix_tool_fits_detector(kind, tool), expected);
            }
        }
    }
}

mod resolve_autofix_tool {
    use super::*;

    #[test]
    fn resolves_default_and_explicit_pairs_fail_closed() {
        assert_eq!(
            resolve_autofix_tool(CandidateDetectorKind::ClippyConfig, None),
            Some(AutofixToolKind::ClippyFix)
        );
        assert_eq!(
            resolve_autofix_tool(
                CandidateDetectorKind::ClippyConfig,
                Some(AutofixToolKind::ClippyFix)
            ),
            Some(AutofixToolKind::ClippyFix)
        );
        assert_eq!(
            resolve_autofix_tool(
                CandidateDetectorKind::ClippyConfig,
                Some(AutofixToolKind::AstGrepRewrite)
            ),
            None
        );
        assert_eq!(
            resolve_autofix_tool(CandidateDetectorKind::AstGrepRule, None),
            Some(AutofixToolKind::AstGrepRewrite)
        );
        assert_eq!(
            resolve_autofix_tool(
                CandidateDetectorKind::AstGrepRule,
                Some(AutofixToolKind::AstGrepRewrite)
            ),
            Some(AutofixToolKind::AstGrepRewrite)
        );
        assert_eq!(
            resolve_autofix_tool(
                CandidateDetectorKind::AstGrepRule,
                Some(AutofixToolKind::ClippyFix)
            ),
            None
        );
        for kind in
            [CandidateDetectorKind::XtaskVerifyCheck, CandidateDetectorKind::GeneratorImprovement]
        {
            assert_eq!(resolve_autofix_tool(kind, None), None);
            assert_eq!(resolve_autofix_tool(kind, Some(AutofixToolKind::ClippyFix)), None);
            assert_eq!(resolve_autofix_tool(kind, Some(AutofixToolKind::AstGrepRewrite)), None);
        }
    }
}

mod ast_grep_rule_yaml_has_fix {
    use super::*;

    #[test]
    fn accepts_string_and_template_object_fixes_and_rejects_missing_or_invalid() {
        assert!(ast_grep_rule_yaml_has_fix(
            b"id: unwrap\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n"
        ));
        assert!(ast_grep_rule_yaml_has_fix(
            b"id: delete\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: \"\"\n"
        ));
        assert!(ast_grep_rule_yaml_has_fix(
            b"id: nested\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix:\n  template: $X.unwrap_or_default()\n"
        ));
        assert!(ast_grep_rule_yaml_has_fix(b"id: r1\nfix: a\n---\nid: r2\nfix:\n  template: b\n"));

        for bad in [
            &[0xffu8, 0xfeu8][..],
            b":\n  - [\n",
            b"",
            b"   \n",
            b"- item\n",
            b"just a scalar\n",
            b"id: no-fix\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\n",
            b"id: null-fix\nfix: null\n",
            b"id: num-fix\nfix: 42\n",
            b"id: empty-hash\nfix: {}\n",
            b"id: non-string-template\nfix:\n  template: 123\n",
            b"id: r1\nfix: a\n---\nid: r2\nrule:\n  pattern: $X\n",
        ] {
            assert!(
                !ast_grep_rule_yaml_has_fix(bad),
                "must reject {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }
}

mod resolve_draft_autofix_tool {
    use super::*;

    #[test]
    fn accepts_valid_clippy_and_ast_grep_fix_candidates() -> Result<(), String> {
        let clippy_spec = CandidateSpec::try_new("clippy::needless_return".to_owned())
            .map_err(|e| e.to_string())?;
        let yaml_spec = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        let fix_bytes = b"id: r\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: $X\n";

        assert_eq!(
            resolve_draft_autofix_tool(
                CandidateDetectorKind::ClippyConfig,
                &clippy_spec,
                None,
                None
            ),
            Ok(AutofixToolKind::ClippyFix)
        );
        assert_eq!(
            resolve_draft_autofix_tool(
                CandidateDetectorKind::ClippyConfig,
                &clippy_spec,
                Some(AutofixToolKind::ClippyFix),
                None
            ),
            Ok(AutofixToolKind::ClippyFix)
        );
        assert_eq!(
            resolve_draft_autofix_tool(
                CandidateDetectorKind::AstGrepRule,
                &yaml_spec,
                None,
                Some(fix_bytes)
            ),
            Ok(AutofixToolKind::AstGrepRewrite)
        );
        assert_eq!(
            resolve_draft_autofix_tool(
                CandidateDetectorKind::AstGrepRule,
                &yaml_spec,
                Some(AutofixToolKind::AstGrepRewrite),
                Some(fix_bytes)
            ),
            Ok(AutofixToolKind::AstGrepRewrite)
        );
        Ok(())
    }

    #[test]
    fn rejects_incompatible_inline_and_no_fix_candidates() -> Result<(), String> {
        let clippy_spec = CandidateSpec::try_new("clippy::needless_return".to_owned())
            .map_err(|e| e.to_string())?;
        let yaml_spec = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        let inline_spec =
            CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        let no_fix_bytes = b"id: r\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\n";

        let err_gen = resolve_draft_autofix_tool(
            CandidateDetectorKind::GeneratorImprovement,
            &clippy_spec,
            None,
            None,
        );
        assert!(matches!(
            err_gen,
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                field: "autofix_tool",
                ref detail,
            }) if detail.contains("has no fitting autofix tool")
        ));

        let err_mismatch = resolve_draft_autofix_tool(
            CandidateDetectorKind::ClippyConfig,
            &clippy_spec,
            Some(AutofixToolKind::AstGrepRewrite),
            None,
        );
        assert!(matches!(
            err_mismatch,
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                field: "autofix_tool",
                ref detail,
            }) if detail.contains("does not fit")
        ));

        let err_inline = resolve_draft_autofix_tool(
            CandidateDetectorKind::AstGrepRule,
            &inline_spec,
            None,
            None,
        );
        assert!(matches!(
            err_inline,
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                field: "autofix_tool",
                ref detail,
            }) if detail.contains("inline ast-grep pattern")
        ));

        for bytes in [None, Some(&no_fix_bytes[..])] {
            let err_no_fix = resolve_draft_autofix_tool(
                CandidateDetectorKind::AstGrepRule,
                &yaml_spec,
                None,
                bytes,
            );
            assert!(matches!(
                err_no_fix,
                Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                    field: "autofix_tool",
                    ref detail,
                }) if detail.contains("does not define a `fix` rewrite")
            ));
        }
        Ok(())
    }
}

mod autofix_command_spec {
    use super::*;

    #[test]
    fn builds_scoped_clippy_fix_and_ast_grep_scan_update_all() -> Result<(), String> {
        let dir = fresh_dir("rti-autofix-cmd");
        let programs =
            BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).map_err(|e| e.to_string())?;
        let wd = parse_backtest_working_dir(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        let lint = CandidateSpec::try_new("clippy::needless_return".to_owned())
            .map_err(|e| e.to_string())?;
        let rule =
            CandidateSpec::try_new("rules/unwrap.yml".to_owned()).map_err(|e| e.to_string())?;

        let clippy = autofix_command_spec(AutofixToolKind::ClippyFix, &lint, wd.clone(), &programs);
        assert_eq!(clippy.program.as_str(), "cargo");
        assert_eq!(clippy.working_dir.as_ref(), Some(&wd));
        assert_eq!(
            clippy.args.as_slice(),
            [
                "clippy",
                "--fix",
                "--allow-dirty",
                "--allow-staged",
                "--workspace",
                "--all-targets",
                "--",
                "-A",
                "warnings",
                "--force-warn",
                "clippy::needless_return",
            ]
        );

        let ag =
            autofix_command_spec(AutofixToolKind::AstGrepRewrite, &rule, wd.clone(), &programs);
        assert_eq!(ag.program.as_str(), "ast-grep");
        assert_eq!(ag.working_dir.as_ref(), Some(&wd));
        assert_eq!(ag.args.as_slice(), ["scan", "--rule", "rules/unwrap.yml", "--update-all", "."]);
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod candidate_rule_file_requirement {
    use super::*;

    #[test]
    fn requires_yaml_file_strictly_for_ast_grep_yaml_paths() {
        for &kind in CandidateDetectorKind::members() {
            for is_yaml in [false, true] {
                let expected = if kind == CandidateDetectorKind::AstGrepRule && is_yaml {
                    CandidateRuleFileRequirement::RequiredYamlRuleFile
                } else {
                    CandidateRuleFileRequirement::InlineOrNonRuleFile
                };
                assert_eq!(candidate_rule_file_requirement(kind, is_yaml), expected);
            }
        }
    }
}

mod classify_rule_file_target {
    use super::*;

    #[test]
    fn partitions_missing_regular_and_non_regular_targets() {
        assert_eq!(classify_rule_file_target(false, false), RuleFileTargetValidity::Missing);
        assert_eq!(classify_rule_file_target(false, true), RuleFileTargetValidity::Missing);
        assert_eq!(classify_rule_file_target(true, true), RuleFileTargetValidity::RegularFile);
        assert_eq!(classify_rule_file_target(true, false), RuleFileTargetValidity::NotRegularFile);
    }
}

mod decide_rule_file_resolution {
    use super::*;

    #[test]
    fn covers_every_requirement_and_target_validity_combination() {
        use CandidateRuleFileRequirement::{InlineOrNonRuleFile, RequiredYamlRuleFile};
        use RuleFileResolution::{
            ReadOptionalFile, RejectMissing, RejectNotRegularFile, StageRequiredYamlFile,
            TreatAsInline,
        };
        use RuleFileTargetValidity::{Missing, NotRegularFile, RegularFile};

        assert_eq!(
            decide_rule_file_resolution(RequiredYamlRuleFile, RegularFile),
            StageRequiredYamlFile
        );
        assert_eq!(decide_rule_file_resolution(RequiredYamlRuleFile, Missing), RejectMissing);
        assert_eq!(
            decide_rule_file_resolution(RequiredYamlRuleFile, NotRegularFile),
            RejectNotRegularFile
        );
        assert_eq!(decide_rule_file_resolution(InlineOrNonRuleFile, RegularFile), ReadOptionalFile);
        assert_eq!(decide_rule_file_resolution(InlineOrNonRuleFile, Missing), TreatAsInline);
        assert_eq!(decide_rule_file_resolution(InlineOrNonRuleFile, NotRegularFile), TreatAsInline);
    }
}

mod resolved_candidate_content {
    use super::*;

    mod as_bytes {
        use super::*;

        #[test]
        fn exposes_bytes_for_file_variants_and_none_for_inline() {
            let req = ResolvedCandidateContent::RequiredRuleFile(b"id: r\n".to_vec());
            let opt = ResolvedCandidateContent::OptionalFile(b"opt".to_vec());
            let inl = ResolvedCandidateContent::Inline;
            assert_eq!(req.as_bytes(), Some(&b"id: r\n"[..]));
            assert_eq!(opt.as_bytes(), Some(&b"opt"[..]));
            assert_eq!(inl.as_bytes(), None);
        }
    }

    mod required_rule_bytes {
        use super::*;

        #[test]
        fn exposes_bytes_strictly_for_required_rule_files() {
            let req = ResolvedCandidateContent::RequiredRuleFile(b"id: r\n".to_vec());
            let opt = ResolvedCandidateContent::OptionalFile(b"opt".to_vec());
            let inl = ResolvedCandidateContent::Inline;
            assert_eq!(req.required_rule_bytes(), Some(&b"id: r\n"[..]));
            assert_eq!(opt.required_rule_bytes(), None);
            assert_eq!(inl.required_rule_bytes(), None);
        }
    }

    mod into_bytes {
        use super::*;

        #[test]
        fn consumes_file_variants_and_returns_none_for_inline() {
            assert_eq!(
                ResolvedCandidateContent::RequiredRuleFile(b"id: r\n".to_vec()).into_bytes(),
                Some(b"id: r\n".to_vec())
            );
            assert_eq!(
                ResolvedCandidateContent::OptionalFile(b"opt".to_vec()).into_bytes(),
                Some(b"opt".to_vec())
            );
            assert_eq!(ResolvedCandidateContent::Inline.into_bytes(), None);
        }
    }
}

mod resolve_candidate_content {
    use super::*;

    #[test]
    fn resolves_strictly_against_repo_and_rejects_missing_or_non_file_yaml() -> Result<(), String> {
        let dir = fresh_dir("rti-resolve-cand");
        let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        let yml = dir.join("rule.yml");
        fs::write(&yml, b"id: test\n").map_err(|e| e.to_string())?;
        let opt_file = dir.join("custom.txt");
        fs::write(&opt_file, b"opt-bytes").map_err(|e| e.to_string())?;
        let dir_yml = dir.join("folder.yaml");
        fs::create_dir_all(&dir_yml).map_err(|e| e.to_string())?;

        // Relative YAML -> RequiredRuleFile
        let rel = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &rel)
                .map_err(|e| e.to_string())?,
            ResolvedCandidateContent::RequiredRuleFile(b"id: test\n".to_vec())
        );

        // Absolute YAML -> RequiredRuleFile
        let abs = CandidateSpec::try_new(yml.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &abs)
                .map_err(|e| e.to_string())?,
            ResolvedCandidateContent::RequiredRuleFile(b"id: test\n".to_vec())
        );

        // Existing regular file for non-AstGrepRule -> OptionalFile
        let opt = CandidateSpec::try_new("custom.txt".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_candidate_content(&repo, CandidateDetectorKind::ClippyConfig, &opt)
                .map_err(|e| e.to_string())?,
            ResolvedCandidateContent::OptionalFile(b"opt-bytes".to_vec())
        );

        // Inline spec and non-AstGrep directory -> Inline
        let inline = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &inline)
                .map_err(|e| e.to_string())?,
            ResolvedCandidateContent::Inline
        );
        let dir_spec =
            CandidateSpec::try_new("folder.yaml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_candidate_content(&repo, CandidateDetectorKind::ClippyConfig, &dir_spec)
                .map_err(|e| e.to_string())?,
            ResolvedCandidateContent::Inline
        );

        // Missing YAML for AstGrepRule (even if Cargo.toml exists in CWD) -> InvalidConfig
        let missing = CandidateSpec::try_new("absent.yml".to_owned()).map_err(|e| e.to_string())?;
        assert!(matches!(
            resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &missing),
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                field: "candidate",
                ref detail,
            }) if detail.contains("does not exist")
        ));

        // Directory YAML for AstGrepRule -> InvalidConfig
        assert!(matches!(
            resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &dir_spec),
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                field: "candidate",
                ref detail,
            }) if detail.contains("is not a regular file")
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            symlink(dir.join("nowhere.yml"), dir.join("dangling.yml"))
                .map_err(|e| e.to_string())?;
            let dangling =
                CandidateSpec::try_new("dangling.yml".to_owned()).map_err(|e| e.to_string())?;
            assert!(matches!(
                resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &dangling),
                Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                    field: "candidate",
                    ref detail,
                }) if detail.contains("does not exist")
            ));

            let locked = dir.join("unreadable.yml");
            fs::write(&locked, b"id: locked\n").map_err(|e| e.to_string())?;
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))
                .map_err(|e| e.to_string())?;
            let locked_spec =
                CandidateSpec::try_new("unreadable.yml".to_owned()).map_err(|e| e.to_string())?;
            let read_err =
                resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &locked_spec);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o644))
                .map_err(|e| e.to_string())?;
            assert!(matches!(
                read_err,
                Err(symbiote_babl_runner::error::RunnerError::Io {
                    operation: "read candidate rule file",
                    ..
                })
            ));
        }

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod measure_candidate_spec_footprint_from_bytes {
    use super::*;

    #[test]
    fn measures_valid_utf8_bytes_and_falls_back_for_none_or_binary() -> Result<(), String> {
        let spec =
            CandidateSpec::try_new("rules/unwrap.yml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(
            measure_candidate_spec_footprint_from_bytes(&spec, Some(b"id: r\nlang: rust\n")),
            (2, 17)
        );
        assert_eq!(measure_candidate_spec_footprint_from_bytes(&spec, Some(b"")), (1, 0));
        assert_eq!(
            measure_candidate_spec_footprint_from_bytes(&spec, Some(&[0xffu8, 0xfeu8])),
            (1, 16)
        );
        assert_eq!(measure_candidate_spec_footprint_from_bytes(&spec, None), (1, 16));
        Ok(())
    }
}

mod measure_candidate_spec_footprint {
    use super::*;

    #[test]
    fn resolves_strictly_against_repo_and_never_falls_back_to_cwd() -> Result<(), String> {
        let dir = fresh_dir("rti-footprint");
        let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        let rule_file = dir.join("rule.yml");
        fs::write(&rule_file, "id: test\nlanguage: rust\n").map_err(|e| e.to_string())?;
        let bin_file = dir.join("bin.rule");
        fs::write(&bin_file, [0xffu8, 0xfeu8]).map_err(|e| e.to_string())?;

        let rel = CandidateSpec::try_new("rule.yml".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(measure_candidate_spec_footprint(&repo, &rel), (2, 24));
        let abs = CandidateSpec::try_new(rule_file.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?;
        assert_eq!(measure_candidate_spec_footprint(&repo, &abs), (2, 24));
        let bin = CandidateSpec::try_new("bin.rule".to_owned()).map_err(|e| e.to_string())?;
        assert_eq!(measure_candidate_spec_footprint(&repo, &bin), (1, 8));

        // `Cargo.toml` exists in the test process CWD, NOT in `dir`: must NOT read CWD's file!
        let cwd_only =
            CandidateSpec::try_new("Cargo.toml".to_owned()).map_err(|e| e.to_string())?;
        assert!(std::path::Path::new("Cargo.toml").is_file());
        assert!(!dir.join("Cargo.toml").exists());
        assert_eq!(measure_candidate_spec_footprint(&repo, &cwd_only), (1, "Cargo.toml".len()));

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod prepare_staged_rule_file_with_io {
    use super::*;

    #[test]
    fn stages_bytes_rejects_invalid_paths_and_cleans_up_on_write_failure() -> Result<(), String> {
        let dir = fresh_dir("rti-stage-io");
        let fix_oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(11).ok_or("nz")?);

        // Happy path
        let staged = prepare_staged_rule_file_with_io(
            &dir,
            &fix_oid,
            &temp_id,
            b"id: ok\n",
            &mut |p| fs::create_dir(p),
            &mut |p, b| fs::write(p, b),
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(
            staged,
            StagedRuleFile {
                stage_dir: staged.stage_dir.clone(),
                rule_path: staged.stage_dir.join("rule.yml"),
                rule_spec: CandidateSpec::try_new(
                    staged.stage_dir.join("rule.yml").to_string_lossy().into_owned()
                )
                .map_err(|e| e.to_string())?,
            }
        );
        assert_eq!(fs::read(&staged.rule_path).map_err(|e| e.to_string())?, b"id: ok\n");

        // Oversized scratch_dir (>4096) fails scratch_dir absolutization; near-limit absolute
        // scratch_dir (<=4096) overflows CandidateSpec once stage suffix + rule.yml are joined.
        let over_scratch = PathBuf::from(format!("/{}", "a".repeat(4100)));
        assert!(matches!(
            prepare_staged_rule_file_with_io(
                &over_scratch,
                &fix_oid,
                &temp_id,
                b"id: x\n",
                &mut |_| Ok(()),
                &mut |_, _| Ok(()),
            ),
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                field: "scratch_dir",
                ..
            })
        ));
        let huge = PathBuf::from(format!("/{}", "a".repeat(4080)));
        let mut dir_called = false;
        let mut write_called_huge = false;
        let huge_err = prepare_staged_rule_file_with_io(
            &huge,
            &fix_oid,
            &temp_id,
            b"id: x\n",
            &mut |_| {
                dir_called = true;
                Ok(())
            },
            &mut |_, _| {
                write_called_huge = true;
                Ok(())
            },
        );
        assert!(matches!(
            huge_err,
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig { field: "candidate", .. })
        ));
        assert!(!dir_called);
        assert!(!write_called_huge);

        // Relative scratch_dir is absolutized before constructing rule_path and rule_spec.
        let rel_staged = prepare_staged_rule_file_with_io(
            std::path::Path::new("relative-stage-root"),
            &fix_oid,
            &temp_id,
            b"id: rel\n",
            &mut |_| Ok(()),
            &mut |_, _| Ok(()),
        )
        .map_err(|e| e.to_string())?;
        assert!(rel_staged.stage_dir.is_absolute());
        assert!(rel_staged.rule_path.is_absolute());
        assert!(std::path::Path::new(rel_staged.rule_spec.as_str()).is_absolute());

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn cleans_up_partial_dir_on_io_failures() -> Result<(), String> {
        let dir = fresh_dir("rti-stage-io-err");
        let fix_oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(12).ok_or("nz")?);

        // create_dir failure -> Io error, write not called
        let mut write_called = false;
        let mkdir_err = prepare_staged_rule_file_with_io(
            &dir,
            &fix_oid,
            &temp_id,
            b"id: x\n",
            &mut |_| Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exists")),
            &mut |_, _| {
                write_called = true;
                Ok(())
            },
        );
        assert!(matches!(
            mkdir_err,
            Err(symbiote_babl_runner::error::RunnerError::Io {
                operation: "create staged rule directory",
                ..
            })
        ));
        assert!(!write_called);

        // write failure -> removes newly created stage_dir and returns Io error
        let mut created_dir = PathBuf::new();
        let write_err = prepare_staged_rule_file_with_io(
            &dir,
            &fix_oid,
            &temp_id,
            b"id: x\n",
            &mut |p| {
                created_dir = p.to_path_buf();
                fs::create_dir(p)
            },
            &mut |_, _| Err(std::io::Error::other("disk full")),
        );
        assert!(matches!(
            write_err,
            Err(symbiote_babl_runner::error::RunnerError::Io {
                operation: "write staged rule file",
                ..
            })
        ));
        assert!(!created_dir.exists(), "partial stage directory must be removed on write failure");

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod prepare_staged_rule_file {
    use super::*;

    #[test]
    fn creates_unique_staged_copy_and_refuses_collisions() -> Result<(), String> {
        let dir = fresh_dir("rti-stage");
        let fix_oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
        let temp_a = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(21).ok_or("nz")?);
        let temp_b = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(22).ok_or("nz")?);

        let s1 = prepare_staged_rule_file(&dir, &fix_oid, &temp_a, b"id: a\n")
            .map_err(|e| e.to_string())?;
        let s2 = prepare_staged_rule_file(&dir, &fix_oid, &temp_b, b"id: b\n")
            .map_err(|e| e.to_string())?;
        assert_ne!(s1.stage_dir, s2.stage_dir);
        assert_eq!(fs::read(&s1.rule_path).map_err(|e| e.to_string())?, b"id: a\n");
        assert_eq!(fs::read(&s2.rule_path).map_err(|e| e.to_string())?, b"id: b\n");

        // Reusing the same owner/seq collides with s1.stage_dir and fails closed without overwriting.
        let temp_dup = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(21).ok_or("nz")?);
        let dup_err = prepare_staged_rule_file(&dir, &fix_oid, &temp_dup, b"id: clobber\n");
        assert!(matches!(
            dup_err,
            Err(symbiote_babl_runner::error::RunnerError::Io {
                operation: "create staged rule directory",
                ..
            })
        ));
        assert_eq!(fs::read(&s1.rule_path).map_err(|e| e.to_string())?, b"id: a\n");

        // Near-limit absolute scratch_dir fails closed with InvalidConfig (candidate overflow).
        let huge = PathBuf::from(format!("/{}", "a".repeat(4080)));
        assert!(matches!(
            prepare_staged_rule_file(&huge, &fix_oid, &temp_a, b"id: x\n"),
            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig { field: "candidate", .. })
        ));

        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}

mod classify_unratified_rule_guidance {
    use super::*;

    #[test]
    fn classifies_all_unratified_proposal_states() {
        assert_eq!(classify_unratified_rule_guidance(None), UnratifiedRuleGuidance::ProposeFirst);
        for &status in ClaimStatus::members() {
            let expected = if status.is_terminal() {
                UnratifiedRuleGuidance::ReproposeAfterTerminal
            } else {
                UnratifiedRuleGuidance::DecideExistingProposal
            };
            assert_eq!(classify_unratified_rule_guidance(Some(status)), expected);
        }
    }
}

mod parse_porcelain_changed_files {
    use super::*;

    /// Exact 25 legal single-path `git-status(1)` Porcelain v1 `XY` pairs:
    /// 4 worktree-only + 12 index M/T/A + 1 index D + 7 unmerged + 1 untracked.
    const LEGAL_SINGLE_PATH_XY: [&str; 25] = [
        " M", " T", " A", " D", "M ", "MM", "MT", "MD", "T ", "TM", "TT", "TD", "A ", "AM", "AT",
        "AD", "D ", "DD", "AU", "UD", "UA", "DU", "AA", "UU", "??",
    ];

    /// Exact 10 legal rename/copy `git-status(1)` Porcelain v1 `XY` pairs.
    const LEGAL_RENAME_COPY_XY: [&str; 10] =
        ["R ", "RM", "RT", "RD", " R", "C ", "CM", "CT", "CD", " C"];

    #[test]
    fn parses_empty_and_preserves_spaces_quotes_utf8_and_renames_copies() -> Result<(), String> {
        assert_eq!(
            parse_porcelain_changed_files("").map_err(|e| e.to_string())?,
            Vec::<String>::new()
        );

        let stream = concat!(
            " M  b/f\0",
            " M trail \0",
            " M  \0",
            " M has\"quote.rs\0",
            " M a\nb.rs\0",
            " M old -> new\0",
            " M café.rs\0",
            "??  untracked \0",
            "R   b/new name.rs\0 b/old name.rs\0",
            "RM  b/renamed_mod.rs\0orig.rs\0",
            " R worktree_ren.rs\0src_ren.rs\0",
            "C   b/copied.rs\0orig.rs\0",
            " C worktree_copy.rs\0src_copy.rs\0",
            "T  symlink\0",
            "A  added.rs\0",
            "D  deleted.rs\0",
            "UU conflict.rs\0",
            " M  after.rs\0",
        );
        let parsed = parse_porcelain_changed_files(stream).map_err(|e| e.to_string())?;
        assert_eq!(
            parsed,
            vec![
                " b/f".to_owned(),
                "trail ".to_owned(),
                " ".to_owned(),
                "has\"quote.rs".to_owned(),
                "a\nb.rs".to_owned(),
                "old -> new".to_owned(),
                "café.rs".to_owned(),
                " untracked ".to_owned(),
                " b/new name.rs".to_owned(),
                " b/renamed_mod.rs".to_owned(),
                "worktree_ren.rs".to_owned(),
                " b/copied.rs".to_owned(),
                "worktree_copy.rs".to_owned(),
                "symlink".to_owned(),
                "added.rs".to_owned(),
                "deleted.rs".to_owned(),
                "conflict.rs".to_owned(),
                " after.rs".to_owned(),
            ]
        );

        // Exercise every single one of the 35 legal git-status(1) Porcelain v1 XY pairs.
        for xy in LEGAL_SINGLE_PATH_XY {
            let record = format!("{xy} path.rs\0");
            assert_eq!(
                parse_porcelain_changed_files(&record).map_err(|e| e.to_string())?,
                vec!["path.rs".to_owned()],
                "legal single-path XY {xy:?} must succeed"
            );
        }
        for xy in LEGAL_RENAME_COPY_XY {
            let record = format!("{xy} dest.rs\0orig.rs\0");
            assert_eq!(
                parse_porcelain_changed_files(&record).map_err(|e| e.to_string())?,
                vec!["dest.rs".to_owned()],
                "legal rename/copy XY {xy:?} must succeed"
            );
        }
        Ok(())
    }

    #[test]
    fn fails_closed_on_malformed_truncated_non_nul_and_non_ascii_headers() {
        let malformed_cases = [
            // Missing trailing NUL / non--z newline format / trailing garbage after final NUL
            " M src/lib.rs\n",
            " M src/lib.rs",
            " M src/lib.rs\0trailing",
            // Empty NUL fields and short records (< 4 bytes, including empty path at exact len 3)
            "\0",
            " M a.rs\0\0",
            "M\0",
            " M\0",
            " M \0",
            // Missing space separator at byte 2
            " MMa.rs\0",
            " M\ta.rs\0",
            "??a.rs\0",
            // Invalid XY pairs (unmodified, ignored, unknown, and impossible tracked pairings)
            "   a.rs\0",
            "?M a.rs\0",
            "M? a.rs\0",
            "!! ignored.rs\0",
            "!! ignored.rs\0orig.rs\0",
            "MU bad.rs\0",
            "U  bad.rs\0",
            " U bad.rs\0",
            "RU bad.rs\0",
            "RR bad.rs\0",
            "X  a.rs\0",
            "MX a.rs\0",
            // Non-ASCII UTF-8 bytes inside header positions 0..3 (must fail closed, never panic)
            "éa/f\0",
            "aaéb\0",
            "é a.rs\0",
            "Méa.rs\0",
            // Truncated rename/copy missing <orig_path> or empty <orig_path>
            "R  new.rs\0",
            " R new.rs\0",
            "C  new.rs\0",
            " C new.rs\0",
            "R  new.rs\0\0",
            "C  new.rs\0\0",
        ];
        for raw in malformed_cases {
            let res = parse_porcelain_changed_files(raw);
            assert!(
                matches!(
                    res,
                    Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                        field: "git_status",
                        ..
                    })
                ),
                "expected InvalidConfig(git_status) for {raw:?}, got {res:?}"
            );
        }

        // Exhaustively verify all 30 excluded tracked XY pairs (unmodified `  ` + 29 impossible
        // pairs from the 8x8 tracked matrix) are rejected with both one path field and two path
        // fields (so misclassifying an excluded pair as RenameOrCopy cannot pass by accident).
        let tracked = [' ', 'M', 'T', 'A', 'D', 'R', 'C', 'U'];
        let mut rejected_tracked_count = 0usize;
        for x in tracked {
            for y in tracked {
                let xy = format!("{x}{y}");
                if LEGAL_SINGLE_PATH_XY.contains(&xy.as_str())
                    || LEGAL_RENAME_COPY_XY.contains(&xy.as_str())
                {
                    continue;
                }
                rejected_tracked_count += 1;
                for raw in [format!("{xy} path.rs\0"), format!("{xy} dst.rs\0src.rs\0")] {
                    let res = parse_porcelain_changed_files(&raw);
                    assert!(
                        matches!(
                            res,
                            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                                field: "git_status",
                                ..
                            })
                        ),
                        "expected impossible tracked XY {xy:?} ({raw:?}) to fail closed, got {res:?}"
                    );
                }
            }
        }
        assert_eq!(rejected_tracked_count, 30);
    }
}
