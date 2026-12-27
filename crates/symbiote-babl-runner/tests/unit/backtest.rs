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
    BACKTEST_SCRATCH_ROOT_DIR_NAME, BACKTEST_TARGET_PREFIX, BablFBacktestOptions, BacktestPrograms,
    BacktestRuntimeBins, BurndownReport, DEFAULT_BACKTEST_PLAN_FILE, DEFAULT_BACKTEST_TIMEOUT_SECS,
    DraftBranchName, QueuePlanTaskDisposition, admit_and_encode_backtest_event,
    autofix_command_spec, build_backtest_event_from_summary, build_maintenance_footprint,
    clamp_finding_count, classify_queue_plan_task_outcome, count_detector_findings,
    dag_chart_add_command_spec, dag_chart_show_command_spec, default_autofix_tool_for,
    derive_burndown_task_id, derive_default_rule_id_with_prefix, detector_command_spec,
    evaluate_commit_in_detached_worktree, execute_babl_f_backtest_with_ports,
    execute_babl_f_backtest_with_programs, execute_draft_branch_burndown,
    existing_burndown_task_matches_json, extract_catch_witness, format_burndown_task_description,
    format_burndown_task_title, is_dag_chart_duplicate_task_stderr,
    measure_candidate_spec_footprint, parse_autofix_tool_kind_arg, parse_backtest_repo_path,
    parse_backtest_rule_id, parse_backtest_summary, parse_backtest_working_dir,
    parse_burndown_mode_arg, parse_candidate_detector_kind_arg, parse_porcelain_changed_files,
    prepare_isolated_target_dir, resolve_backtest_plan_file,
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

    assert_eq!(count_detector_findings("line1\nline2", "", true), 0);
    assert_eq!(count_detector_findings("line1\n\nline2\n", "", false), 2);
    assert_eq!(count_detector_findings("  ", "err1\n", false), 1);
    assert_eq!(count_detector_findings("", "", false), 1);

    assert_eq!(extract_catch_witness("ok", "", true), None);
    assert_eq!(extract_catch_witness("", "err\x07line\nsecond", false), Some("errline".to_owned()));
    assert_eq!(extract_catch_witness("out line", "  ", false), Some("out line".to_owned()));
    assert_eq!(
        extract_catch_witness("", "", false),
        Some("detector exited with non-zero status".to_owned())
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
        ScriptedRunner::env_out(1, "", "error: unwrap_used found"),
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
        ScriptedRunner::env_out(1, "hit", ""),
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
            ScriptedRunner::env_out(1, "hit", ""),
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
            ScriptedRunner::env_out(1, "hit", ""),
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
        ScriptedRunner::env_out(1, "hit", ""),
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
        ScriptedRunner::env_out(1, "hit", ""),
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
        ScriptedRunner::env_out(1, "hit", ""),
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
            ScriptedRunner::env_out(1, "hit", ""),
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
            ScriptedRunner::env_out(1, "hit", ""),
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
        ScriptedRunner::env_out(1, "caught", ""),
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
        ScriptedRunner::env_out(1, "caught", ""),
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
                ScriptedRunner::env_out(1, "", "caught"),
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
            ScriptedRunner::env_out(1, "hit", ""),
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
                "T-BURNDOWN-RULE-UNWRAP".to_owned(),
            ]
        );

        let mut d_opts = q_opts.clone();
        d_opts.burndown_mode = BurndownMode::DraftBranch;
        d_opts.draft_branch =
            Some(DraftBranchName::try_new("draft/ok".to_owned()).map_err(|e| e.to_string())?);
        let mut dr = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(1, "hit", ""),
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
    fn covers_idempotent_queue_reuse_and_explicit_plan_path() -> Result<(), String> {
        let dir = fresh_dir("rti-exec-programs-reuse");
        let clock = ManualClock::new();
        let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(38).ok_or("nz")?);
        let rat_log = dir.join("rat.jsonl");
        write_ratified_log(&rat_log, "rule:unwrap")?;
        let mut reuse_opts = base_opts(&dir)?;
        reuse_opts.signal_log = Some(
            SignalLogPath::try_new(rat_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        reuse_opts.rule_id =
            Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
        reuse_opts.burndown_mode = BurndownMode::QueuePlanTask;
        reuse_opts.plan_file =
            Some(PlanPath::try_new("custom/plan.yaml".to_owned()).map_err(|e| e.to_string())?);
        let show_ok_json = format!(
            r#"{{"id":"T-BURNDOWN-RULE-UNWRAP","title":"Burn down ratified rule rule:unwrap","description":"Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {PARENT_OID}","status":"pending"}}"#
        );
        let log_before_reuse = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;
        let mut qr_reuse = ScriptedRunner::new(vec![
            ScriptedRunner::ok_out(PARENT_OID),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(1, "hit", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::env_out(0, "", ""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::ok_out(""),
            ScriptedRunner::err_out(1, "", "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n"),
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
        assert_eq!(reuse_out.burndown.queued_task_id.as_deref(), Some("T-BURNDOWN-RULE-UNWRAP"));
        let log_after_reuse = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;
        assert!(log_after_reuse.len() > log_before_reuse.len());
        let show_cmd = qr_reuse.recorded.last().ok_or("missing show command")?;
        assert_eq!(show_cmd.program.as_str(), "dag-chart");
        assert_eq!(
            show_cmd.args.as_slice(),
            &[
                "--file".to_owned(),
                "custom/plan.yaml".to_owned(),
                "show".to_owned(),
                "T-BURNDOWN-RULE-UNWRAP".to_owned(),
            ]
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
            ScriptedRunner::env_out(1, "hit", ""),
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
        let mut q_opts = base_opts(&dir)?;
        q_opts.signal_log = Some(
            SignalLogPath::try_new(rat_log.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        );
        q_opts.rule_id =
            Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
        q_opts.burndown_mode = BurndownMode::QueuePlanTask;
        let log_before = fs::read_to_string(&rat_log).map_err(|e| e.to_string())?;

        // Queue failures: add I/O error, non-duplicate add exit, duplicate + show mismatch,
        // duplicate + show non-zero exit, and duplicate + show I/O error.
        let queue_fail_tails: Vec<Vec<ScriptStep>> = vec![
            vec![ScriptStep::Run(Err(ProcessError::IoFailed("add io".to_owned())))],
            vec![ScriptedRunner::err_out(1, "", "qfail")],
            vec![
                ScriptedRunner::err_out(
                    1,
                    "",
                    "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                ),
                ScriptedRunner::ok_out(
                    r#"{"id":"T-BURNDOWN-RULE-UNWRAP","title":"Other task","description":"Other"}"#,
                ),
            ],
            vec![
                ScriptedRunner::err_out(
                    1,
                    "",
                    "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                ),
                ScriptedRunner::err_out(1, "", "show failed"),
            ],
            vec![
                ScriptedRunner::err_out(
                    1,
                    "",
                    "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                ),
                ScriptStep::Run(Err(ProcessError::IoFailed("show io".to_owned()))),
            ],
        ];
        for tail in queue_fail_tails {
            let mut steps = vec![
                ScriptedRunner::ok_out(PARENT_OID),
                ScriptedRunner::ok_out(""),
                ScriptedRunner::env_out(1, "hit", ""),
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
            ScriptedRunner::env_out(1, "h", ""),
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
            ScriptedRunner::env_out(1, "h", ""),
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
        let args: Vec<&str> = spec.args.as_slice().iter().map(String::as_str).collect();
        match args.as_slice() {
            ["-C", _, "worktree", "add", "--detach", path, _]
            | ["-C", _, "worktree", "add", "-b", _, path, _] => {
                self.added_worktrees.push((*path).to_owned());
                let made = fs::create_dir_all(self.repo.join(path));
                assert!(made.is_ok(), "{made:?}");
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            ["-C", _, "worktree", "remove", "--force", path] => {
                self.removed_worktrees.push((*path).to_owned());
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            ["-C", _, "worktree", "prune"] => {
                return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            ["-C", draft_repo, "status", "--porcelain"] => {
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
            ScriptedRunner::env_out(1, "", "caught"),
            ScriptedRunner::env_out(0, "ok", ""),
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
        assert_eq!(
            format_burndown_task_description(CandidateDetectorKind::ClippyConfig, &candidate, &fix),
            format!(
                "Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {FIX_OID}"
            )
        );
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
        );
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
        let spec = dag_chart_show_command_spec(&programs, &plan, "T-BURNDOWN-RULE-UNWRAP");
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
