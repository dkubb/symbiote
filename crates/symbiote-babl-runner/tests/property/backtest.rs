use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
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
    ResolvedCandidateContent, RuleFileResolution, RuleFileTargetValidity, UnratifiedRuleGuidance,
    admit_and_encode_backtest_event, ast_grep_rule_yaml_has_fix, autofix_command_spec,
    autofix_tool_fits_detector, build_ast_grep_inline_pattern_rule,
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
use symbiote_babl_runner::watch::{CommonGitDir, WatchRepoPath, WatchScratchDir, scratch_dir_key};

const FIX_OID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT_OID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

static PROP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_prop_dir(label: &str) -> PathBuf {
    let seq = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("sym-bt-prop-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

enum PropStep {
    Run(Result<ProcessOutput, ProcessError>),
    Env(Result<Option<ProcessOutput>, ProcessFailure>),
}

struct PropRunner {
    steps: VecDeque<PropStep>,
    recorded: Vec<CommandSpec>,
}

impl PropRunner {
    fn new(steps: Vec<PropStep>) -> Self {
        Self { steps: steps.into(), recorded: Vec::new() }
    }

    fn ok(stdout: &str) -> PropStep {
        PropStep::Run(Ok(ProcessOutput::new(ProcessExit::SUCCESS, stdout, "")))
    }

    fn fail(code: u8, stdout: &str, stderr: &str) -> PropStep {
        let exit = ProcessExit::Exited(ExitCode::new(code));
        PropStep::Run(Ok(ProcessOutput::new(exit, stdout, stderr)))
    }

    fn env(code: u8, stdout: &str, stderr: &str) -> PropStep {
        let exit = ProcessExit::Exited(ExitCode::new(code));
        PropStep::Env(Ok(Some(ProcessOutput::new(exit, stdout, stderr))))
    }

    fn env_signaled(stderr: &str) -> PropStep {
        PropStep::Env(Ok(Some(ProcessOutput::new(ProcessExit::Signaled, "", stderr))))
    }

    fn clippy_hit() -> PropStep {
        Self::env(
            101,
            concat!(
                r#"{"reason":"compiler-message","message":{"level":"error","message":"used unwrap","code":{"code":"clippy::unwrap_used"},"rendered":"src/lib.rs:1: error: clippy::unwrap_used\n"}}"#,
                "\n"
            ),
            "",
        )
    }
}

impl ProcessRunner for PropRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.recorded.push(spec.clone());
        match self.steps.pop_front() {
            Some(PropStep::Run(res)) => res,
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
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        match self.steps.pop_front() {
            Some(PropStep::Env(res)) => res,
            _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
        }
    }
}

struct PropStepClock {
    step_ms: u64,
    ticks: AtomicU64,
}

impl PropStepClock {
    const fn new(step_ms: u64) -> Self {
        Self { step_ms, ticks: AtomicU64::new(0) }
    }
}

impl ClockPort for PropStepClock {
    fn now(&self) -> MonotonicInstant {
        let idx = self.ticks.fetch_add(1, Ordering::Relaxed);
        MonotonicInstant::from_millis(idx.saturating_mul(self.step_ms))
    }

    fn sleep(&self, _duration: std::time::Duration) {}
}

fn seed_overflow_file(path: &std::path::Path) -> Option<()> {
    let oid = GitOid::try_new(FIX_OID).ok()?;
    let rid = RuleId::try_new("rule:max".to_owned()).ok()?;
    let max_id = EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, i64::MAX as u64).ok()?;
    let ev = build_backtest_signal_event(symbiote_babl::BacktestEventParams {
        fix_commit: oid,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id: rid,
        stratum: WorkStratum::L2,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        summary: SignalSummary::try_new("ToolCandidateBacktested".to_owned()).ok()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
    });
    let mut log = SignalLog::with_defaults();
    let acc = log.admit(max_id, ev).ok()?;
    fs::write(path, format!("{}\n", encode_babl_signal_record(&acc))).ok()
}

fn seed_ratified_file(path: &std::path::Path, rule_name: &str) -> Option<()> {
    let oid = GitOid::try_new(FIX_OID).ok()?;
    let rule_id = RuleId::try_new(rule_name.to_owned()).ok()?;
    let prop_id = EventId::try_new(13, 1).ok()?;
    let ruling_id = EventId::try_new(14, 1).ok()?;
    let prop = ProposalPayload::try_new(
        rule_id,
        PreventionLayer::DeterministicTool,
        None,
        SignalSummary::try_new("ban unwrap".to_owned()).ok()?,
        RationaleText::try_new("prevent panics".to_owned()).ok()?,
        None,
    )
    .ok()?;
    let ev_p = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::StaticVerify,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Proposed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Proposal(prop),
    })
    .ok()?;
    let ev_r = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: oid,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![prop_id]).ok()?,
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            rationale: RationaleText::try_new("ratified".to_owned()).ok()?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .ok()?;
    let mut log = SignalLog::with_defaults();
    let acc_p = log.admit(prop_id, ev_p).ok()?;
    let acc_r = log.admit(ruling_id, ev_r).ok()?;
    fs::write(
        path,
        format!("{}\n{}\n", encode_babl_signal_record(&acc_p), encode_babl_signal_record(&acc_r)),
    )
    .ok()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn covers_backtest_parsers_helpers_and_execution_pipeline(
        pre_caught in any::<bool>(),
        post_fp_flag in any::<bool>(),
        use_custom_scratch in any::<bool>(),
        has_changes in any::<bool>(),
        use_explicit_plan in any::<bool>(),
    ) {
        // 1. CLI value parsers & domain wrappers
        for (raw, expected) in [
            ("clippy-config", CandidateDetectorKind::ClippyConfig),
            ("clippy_config", CandidateDetectorKind::ClippyConfig),
            ("ast-grep-rule", CandidateDetectorKind::AstGrepRule),
            ("ast_grep_rule", CandidateDetectorKind::AstGrepRule),
            ("xtask-verify-check", CandidateDetectorKind::XtaskVerifyCheck),
            ("xtask_verify_check", CandidateDetectorKind::XtaskVerifyCheck),
            ("generator-improvement", CandidateDetectorKind::GeneratorImprovement),
            ("generator_improvement", CandidateDetectorKind::GeneratorImprovement),
        ] {
            prop_assert_eq!(parse_candidate_detector_kind_arg(raw), Ok(expected));
        }
        prop_assert!(parse_candidate_detector_kind_arg("bad").is_err());

        for (raw, expected) in [
            ("clippy-fix", AutofixToolKind::ClippyFix),
            ("clippy_fix", AutofixToolKind::ClippyFix),
            ("ast-grep-rewrite", AutofixToolKind::AstGrepRewrite),
            ("ast_grep_rewrite", AutofixToolKind::AstGrepRewrite),
        ] {
            prop_assert_eq!(parse_autofix_tool_kind_arg(raw), Ok(expected));
        }
        prop_assert!(parse_autofix_tool_kind_arg("bad").is_err());

        for (raw, expected) in [
            ("disabled", BurndownMode::Disabled),
            ("queue-plan-task", BurndownMode::QueuePlanTask),
            ("queue_plan_task", BurndownMode::QueuePlanTask),
            ("draft-branch", BurndownMode::DraftBranch),
            ("draft_branch", BurndownMode::DraftBranch),
        ] {
            prop_assert_eq!(parse_burndown_mode_arg(raw), Ok(expected));
        }
        prop_assert!(parse_burndown_mode_arg("bad").is_err());

        prop_assert!(DraftBranchName::try_new("draft/p".to_owned()).is_ok());
        prop_assert!(DraftBranchName::from_str("draft/p").is_ok());
        prop_assert!(DraftBranchName::try_new(String::new()).is_err());
        prop_assert!(DraftBranchName::try_new("a".repeat(257)).is_err());
        prop_assert!(DraftBranchName::try_new("a\nb".to_owned()).is_err());
        prop_assert!(DraftBranchName::from_str("").is_err());
        prop_assert!(BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT).is_ok());
        let bad_cargo = BacktestRuntimeBins { cargo: "", ..BacktestRuntimeBins::DEFAULT };
        let bad_ast = BacktestRuntimeBins { ast_grep: "", ..BacktestRuntimeBins::DEFAULT };
        let bad_dag = BacktestRuntimeBins { dag_chart: "", ..BacktestRuntimeBins::DEFAULT };
        prop_assert!(BacktestPrograms::try_new(bad_cargo).is_err());
        prop_assert!(BacktestPrograms::try_new(bad_ast).is_err());
        prop_assert!(BacktestPrograms::try_new(bad_dag).is_err());
        prop_assert!(parse_backtest_working_dir(String::new()).is_err());
        prop_assert!(parse_backtest_repo_path(String::new()).is_err());
        prop_assert!(parse_backtest_rule_id(String::new()).is_err());
        prop_assert!(parse_backtest_summary(String::new()).is_err());
        prop_assert_eq!(clamp_finding_count(2), 2);
        prop_assert_eq!(clamp_finding_count(usize::MAX), u32::MAX);

        for &kind in CandidateDetectorKind::members() {
            let expected = match kind {
                CandidateDetectorKind::ClippyConfig => Some(AutofixToolKind::ClippyFix),
                CandidateDetectorKind::AstGrepRule => Some(AutofixToolKind::AstGrepRewrite),
                CandidateDetectorKind::XtaskVerifyCheck
                | CandidateDetectorKind::GeneratorImprovement => None,
            };
            prop_assert_eq!(default_autofix_tool_for(kind), expected);
        }

        // 2. Footprint, findings, witness, porcelain, command builders
        let dir = fresh_prop_dir("all");
        let rule_file = dir.join("r.yml");
        drop(fs::write(&rule_file, "id: x\nlang: rust\n"));
        let bin_file = dir.join("bin.rule");
        drop(fs::write(&bin_file, [0xffu8, 0xfeu8]));
        if let (Ok(repo), Ok(direct), Ok(rel), Ok(inline), Ok(wd), Ok(yml), Ok(yaml), Ok(pat), Ok(ver), Ok(chk), Ok(sym_only), Ok(long_s)) = (
            WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
            CandidateSpec::try_new(rule_file.to_string_lossy().into_owned()),
            CandidateSpec::try_new("r.yml".to_owned()),
            CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
            parse_backtest_working_dir(dir.to_string_lossy().into_owned()),
            CandidateSpec::try_new("a.yml".to_owned()),
            CandidateSpec::try_new("a.yaml".to_owned()),
            CandidateSpec::try_new("$X.unwrap()".to_owned()),
            CandidateSpec::try_new("verify".to_owned()),
            CandidateSpec::try_new("glossary".to_owned()),
            CandidateSpec::try_new("---".to_owned()),
            CandidateSpec::try_new("a".repeat(100)),
        ) {
            prop_assert_eq!(measure_candidate_spec_footprint(&repo, &direct), (2, 17));
            prop_assert_eq!(measure_candidate_spec_footprint(&repo, &rel), (2, 17));
            prop_assert_eq!(measure_candidate_spec_footprint(&repo, &inline), (1, 19));
            if let Ok(bin_spec) = CandidateSpec::try_new("bin.rule".to_owned()) {
                prop_assert_eq!(measure_candidate_spec_footprint(&repo, &bin_spec), (1, 8));
            }
            if let Ok(trailing) = CandidateSpec::try_new("foo---".to_owned()) {
                let derived = derive_default_rule_id_with_prefix(
                    "backtest",
                    CandidateDetectorKind::ClippyConfig,
                    &trailing,
                );
                prop_assert!(derived.is_ok());
            }

            let r_fb = derive_default_rule_id_with_prefix(
                "backtest",
                CandidateDetectorKind::ClippyConfig,
                &sym_only,
            );
            prop_assert!(r_fb.is_ok());
            if let Ok(rf) = r_fb {
                prop_assert!(derive_burndown_task_id(&rf).starts_with("T-BURNDOWN-"));
            }
            prop_assert!(
                derive_default_rule_id_with_prefix(
                    "backtest",
                    CandidateDetectorKind::ClippyConfig,
                    &long_s
                )
                .is_ok()
            );

            prop_assert!(build_maintenance_footprint(1, 10, 5, 6, CandidateDetectorKind::ClippyConfig).is_ok());
            prop_assert!(build_maintenance_footprint(usize::MAX, 1, 0, 0, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint(1, usize::MAX, 0, 0, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint(1, 1, u64::MAX, 0, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint(1, 1, 0, u64::MAX, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint((MAX_FOOTPRINT_LINES + 1) as usize, 1, 0, 0, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint(1, (MAX_FOOTPRINT_BYTES + 1) as usize, 0, 0, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint(1, 1, u64::from(MAX_FOOTPRINT_RUNTIME_MS) + 1, 0, CandidateDetectorKind::ClippyConfig).is_err());
            prop_assert!(build_maintenance_footprint(1, 1, 0, u64::from(MAX_FOOTPRINT_RUNTIME_MS) + 1, CandidateDetectorKind::ClippyConfig).is_err());

            prop_assert_eq!(
                parse_porcelain_changed_files(" M x.rs\0").ok(),
                Some(vec!["x.rs".to_owned()])
            );

            if let Ok(programs) = BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT) {
                let s_clippy = detector_command_spec(
                    CandidateDetectorKind::ClippyConfig,
                    &inline,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(s_clippy.program.as_str(), "cargo");
                let s_yml = detector_command_spec(
                    CandidateDetectorKind::AstGrepRule,
                    &yml,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(s_yml.args.as_slice()[0].as_str(), "scan");
                let s_yaml = detector_command_spec(
                    CandidateDetectorKind::AstGrepRule,
                    &yaml,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(s_yaml.args.as_slice()[0].as_str(), "scan");
                let s_pat = detector_command_spec(
                    CandidateDetectorKind::AstGrepRule,
                    &pat,
                    wd.clone(),
                    &programs,
                );
                let expected_pat_rule = build_ast_grep_inline_pattern_rule(&pat);
                prop_assert_eq!(s_pat.args.as_slice()[0].as_str(), "scan");
                prop_assert_eq!(s_pat.args.as_slice()[1].as_str(), "--inline-rules");
                prop_assert_eq!(s_pat.args.as_slice()[2].as_str(), expected_pat_rule.as_str());
                let s_ver = detector_command_spec(
                    CandidateDetectorKind::XtaskVerifyCheck,
                    &ver,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(s_ver.args.as_slice().len(), 2);
                let s_chk = detector_command_spec(
                    CandidateDetectorKind::XtaskVerifyCheck,
                    &chk,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(s_chk.args.as_slice().len(), 4);
                let s_gen = detector_command_spec(
                    CandidateDetectorKind::GeneratorImprovement,
                    &chk,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(s_gen.args.as_slice()[0].as_str(), "test");
                let a_clippy = autofix_command_spec(
                    AutofixToolKind::ClippyFix,
                    &inline,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(a_clippy.program.as_str(), "cargo");
                prop_assert_eq!(
                    a_clippy.args.as_slice(),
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
                        inline.as_str(),
                    ]
                );
                let a_yml = autofix_command_spec(
                    AutofixToolKind::AstGrepRewrite,
                    &yml,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(
                    a_yml.args.as_slice(),
                    ["scan", "--rule", yml.as_str(), "--update-all", "."]
                );
                let a_yaml = autofix_command_spec(
                    AutofixToolKind::AstGrepRewrite,
                    &yaml,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(
                    a_yaml.args.as_slice(),
                    ["scan", "--rule", yaml.as_str(), "--update-all", "."]
                );
            }

            // 3. Admit error & overflow
            if let (Ok(oid), Ok(rid), Ok(sum), Ok(id1)) = (
                GitOid::try_new(FIX_OID),
                RuleId::try_new("rule:p".to_owned()),
                SignalSummary::try_new("ToolCandidateBacktested".to_owned()),
                EventId::try_new(BABLF_BACKTEST_PRODUCER_ID, 1),
            ) {
                let ev = build_backtest_signal_event(symbiote_babl::BacktestEventParams {
                    fix_commit: oid,
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    rule_id: rid,
                    stratum: WorkStratum::L2,
                    pre_fix_caught: true,
                    post_fix_false_positives: 0,
                    summary: sum,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                });
                let mut tlog = SignalLog::new(EventCapacity::const_new::<1>(), EventCapacity::const_new::<1>());
                let mut heads = ProducerHeads::new();
                prop_assert!(admit_and_encode_backtest_event(&mut tlog, &mut heads, ev.clone()).is_ok());
                prop_assert!(admit_and_encode_backtest_event(&mut tlog, &mut heads, ev.clone()).is_err());
                let _ = heads.insert(BABLF_BACKTEST_PRODUCER_ID, (u64::MAX, id1));
                prop_assert!(admit_and_encode_backtest_event(&mut tlog, &mut heads, ev).is_err());
            }

            // 4. Full execute_babl_f_backtest_with_ports across Disabled, QueuePlanTask, DraftBranch & errors
            if let (Ok(fix_commit), Ok(sig_path), Ok(scratch_w), Some(nz)) = (
                GitOid::try_new(FIX_OID),
                SignalLogPath::try_new(dir.join("sig.jsonl").to_string_lossy().into_owned()),
                WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()),
                NonZeroU32::new(5),
            ) {
                let clock = ManualClock::new();
                let temp_id = ManualTempIdPort::new(dir.clone(), nz);
                let opts = BablFBacktestOptions {
                    fix_commit: fix_commit.clone(),
                    candidate: inline.clone(),
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    rule_id: None,
                    repo_path: repo.clone(),
                    scratch_dir: Some(scratch_w.clone()),
                    signal_log: Some(sig_path),
                    timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                    stratum: WorkStratum::L2,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    burndown_mode: BurndownMode::Disabled,
                    plan_file: None,
                    draft_branch: None,
                    autofix_tool: None,
                    format: OutputFormat::Json,
                };
                let pre_step =
                    if pre_caught { PropRunner::clippy_hit() } else { PropRunner::env(0, "", "") };
                let post_step = if post_fp_flag {
                    PropRunner::clippy_hit()
                } else {
                    PropRunner::env(0, "", "")
                };
                let mut primary_opts = opts.clone();
                if !use_custom_scratch {
                    primary_opts.scratch_dir = None;
                }
                let mut primary_steps = vec![PropRunner::ok(PARENT_OID)];
                if !use_custom_scratch {
                    primary_steps.push(PropRunner::ok(".git\n"));
                }
                primary_steps.extend([
                    PropRunner::ok(""),
                    pre_step,
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    post_step,
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                ]);
                let mut runner = PropRunner::new(primary_steps);
                let out = execute_babl_f_backtest_with_ports(&primary_opts, &mut runner, &clock, &temp_id);
                prop_assert!(out.is_ok());
                if let Ok(res) = out {
                    let expected_v = if !pre_caught {
                        BacktestVerdict::MissedPreFix
                    } else if post_fp_flag {
                        BacktestVerdict::PostFixFalsePositive
                    } else {
                        BacktestVerdict::CleanCatch
                    };
                    prop_assert_eq!(res.verdict, expected_v);
                    prop_assert_eq!(res.cleaned_worktrees, 2);
                }

                // Ratified QueuePlanTask & DraftBranch
                let rat_file = dir.join("rat.jsonl");
                let _ = seed_ratified_file(&rat_file, "rule:unwrap");
                if let (Ok(rat_sig), Ok(rat_rule), Ok(plan_p), Ok(safe_br), Ok(main_br)) = (
                    SignalLogPath::try_new(rat_file.to_string_lossy().into_owned()),
                    RuleId::try_new("rule:unwrap".to_owned()),
                    PlanPath::try_new(DEFAULT_BACKTEST_PLAN_FILE.to_owned()),
                    DraftBranchName::try_new("draft/p".to_owned()),
                    DraftBranchName::try_new("main".to_owned()),
                ) {
                    let mut q_opts = opts.clone();
                    q_opts.signal_log = Some(rat_sig.clone());
                    q_opts.rule_id = Some(rat_rule.clone());
                    q_opts.burndown_mode = BurndownMode::QueuePlanTask;
                    q_opts.plan_file = if use_explicit_plan { Some(plan_p) } else { None };
                    let mut qr = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok("ok"),
                    ]);
                    prop_assert!(execute_babl_f_backtest_with_ports(&q_opts, &mut qr, &clock, &temp_id).is_ok());

                    // Queue errors
                    for err_step in [
                        PropStep::Run(Err(ProcessError::IoFailed("io".to_owned()))),
                        PropRunner::fail(1, "", "err"),
                    ] {
                        let mut er = PropRunner::new(vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::clippy_hit(),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            err_step,
                        ]);
                        prop_assert!(execute_babl_f_backtest_with_ports(&q_opts, &mut er, &clock, &temp_id).is_err());
                    }

                    // DraftBranch happy path
                    let mut d_opts = opts.clone();
                    d_opts.signal_log = Some(rat_sig);
                    d_opts.rule_id = Some(rat_rule);
                    d_opts.burndown_mode = BurndownMode::DraftBranch;
                    d_opts.draft_branch = Some(safe_br);
                    let porcelain = if has_changes { " M a.rs\0" } else { "" };
                    let mut d_steps = vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::fail(1, "", ""), // show-ref: available
                        PropRunner::ok(""),          // detached worktree add
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(porcelain),
                    ];
                    if has_changes {
                        d_steps.push(PropRunner::ok("")); // add
                        d_steps.push(PropRunner::ok("")); // commit
                        d_steps.push(PropRunner::ok(FIX_OID)); // rev-parse HEAD
                        d_steps.push(PropRunner::ok("")); // branch
                    }
                    d_steps.push(PropRunner::ok(""));
                    d_steps.push(PropRunner::ok(""));
                    let mut dr = PropRunner::new(d_steps);
                    let d_res = execute_babl_f_backtest_with_ports(&d_opts, &mut dr, &clock, &temp_id);
                    prop_assert!(d_res.is_ok());
                    if let Ok(d_out) = d_res {
                        prop_assert_eq!(
                            d_out.burndown.draft_branch.as_deref(),
                            has_changes.then_some("draft/p")
                        );
                    }

                    // Protected branch fail-closed
                    let mut prot_opts = d_opts.clone();
                    prot_opts.draft_branch = Some(main_br);
                    let mut pr = PropRunner::new(Vec::new());
                    prop_assert!(execute_babl_f_backtest_with_ports(&prot_opts, &mut pr, &clock, &temp_id).is_err());

                    // DraftBranch failure paths
                    let draft_tails: Vec<Vec<PropStep>> = vec![
                        vec![PropRunner::ok("")], // show-ref exit 0: already exists
                        vec![PropRunner::fail(128, "", "show-ref")],
                        vec![PropRunner::fail(1, "", ""), PropRunner::fail(128, "", "add")],
                        vec![
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed("fix io".to_owned())))),
                        ],
                        vec![PropRunner::fail(1, "", ""), PropRunner::ok(""), PropRunner::env(1, "", "fix")],
                        vec![
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::fail(1, "", "st"),
                        ],
                        vec![
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(" M x.rs\n"),
                        ],
                        vec![
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(" M x.rs\0"),
                            PropRunner::fail(1, "", "add"),
                        ],
                        vec![
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(" M x.rs\0"),
                            PropRunner::ok(""),
                            PropRunner::fail(1, "", "cm"),
                        ],
                        vec![
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(" M x.rs\0"),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::fail(128, "", "br"),
                        ],
                    ];
                    for tail in draft_tails {
                        let is_malformed_status = tail.len() == 4
                            && matches!(
                                tail.last(),
                                Some(PropStep::Run(Ok(out))) if out.stdout.as_str() == " M x.rs\n"
                            );
                        let mut s = vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::clippy_hit(),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                        ];
                        s.extend(tail);
                        let mut er = PropRunner::new(s);
                        prop_assert!(execute_babl_f_backtest_with_ports(&d_opts, &mut er, &clock, &temp_id).is_err());
                        if is_malformed_status {
                            let had_mutation_cmd = er.recorded.iter().any(|spec| {
                                spec.program.as_str() == "git"
                                    && matches!(
                                        spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str),
                                        Some("add" | "commit" | "checkout" | "branch")
                                    )
                            });
                            prop_assert!(!had_mutation_cmd);
                        }
                    }
                }

                // Error paths: default signal_log discovery fail/ok, directory signal_log, corrupt log, unratified burn-down, bad parent OID, blocker scratch_dir, wt add fail, env err, env None, post fail
                let mut def_log = opts.clone();
                def_log.signal_log = None;
                def_log.scratch_dir = if use_custom_scratch { Some(scratch_w.clone()) } else { None };
                let mut r_def_fail = PropRunner::new(vec![PropRunner::fail(128, "", "not git")]);
                prop_assert!(execute_babl_f_backtest_with_ports(&def_log, &mut r_def_fail, &clock, &temp_id).is_err());
                let mut r_def_ok = PropRunner::new(vec![
                    PropRunner::ok(&format!("{}\n", dir.join("common-git").display())),
                    PropRunner::ok(PARENT_OID),
                    PropRunner::ok(""),
                    PropRunner::clippy_hit(),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::env(0, "", ""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                ]);
                prop_assert!(execute_babl_f_backtest_with_ports(&def_log, &mut r_def_ok, &clock, &temp_id).is_ok());

                // Default scratch_dir errors (both with and without pre-resolved common_git_dir) and oversized common dir for default signal_log
                let bad_temp = ManualTempIdPort::new(PathBuf::from("bad\ntemp"), nz);
                let mut both_none = opts.clone();
                both_none.signal_log = None;
                both_none.scratch_dir = None;
                let mut r_bt1 = PropRunner::new(vec![
                    PropRunner::ok(&format!("{}\n", dir.join("common-git").display())),
                    PropRunner::ok(PARENT_OID),
                ]);
                prop_assert!(execute_babl_f_backtest_with_ports(&both_none, &mut r_bt1, &clock, &bad_temp).is_err());

                let mut sc_none_only = opts.clone();
                sc_none_only.scratch_dir = None;
                let mut r_sc_nf = PropRunner::new(vec![
                    PropRunner::ok(PARENT_OID),
                    PropRunner::fail(128, "", "no git"),
                ]);
                prop_assert!(execute_babl_f_backtest_with_ports(&sc_none_only, &mut r_sc_nf, &clock, &temp_id).is_err());
                let mut r_sc_bt = PropRunner::new(vec![
                    PropRunner::ok(PARENT_OID),
                    PropRunner::ok(".git\n"),
                ]);
                prop_assert!(execute_babl_f_backtest_with_ports(&sc_none_only, &mut r_sc_bt, &clock, &bad_temp).is_err());
                if let Ok(long_r) = WatchRepoPath::try_new("r".repeat(4080)) {
                    let mut lo = opts.clone();
                    lo.signal_log = None;
                    lo.repo_path = long_r;
                    let mut r_lo = PropRunner::new(vec![PropRunner::ok(&"g".repeat(12))]);
                    prop_assert!(execute_babl_f_backtest_with_ports(&lo, &mut r_lo, &clock, &temp_id).is_err());
                }

                let mut dir_log = opts.clone();
                if let Ok(dp) = SignalLogPath::try_new(dir.to_string_lossy().into_owned()) {
                    dir_log.signal_log = Some(dp);
                    let mut r = PropRunner::new(Vec::new());
                    prop_assert!(execute_babl_f_backtest_with_ports(&dir_log, &mut r, &clock, &temp_id).is_err());
                }
                let corrupt_p = dir.join("bad.jsonl");
                drop(fs::write(&corrupt_p, "bad\n"));
                if let Ok(cp) = SignalLogPath::try_new(corrupt_p.to_string_lossy().into_owned()) {
                    let mut co = opts.clone();
                    co.signal_log = Some(cp);
                    let mut r = PropRunner::new(Vec::new());
                    prop_assert!(execute_babl_f_backtest_with_ports(&co, &mut r, &clock, &temp_id).is_err());
                }
                let mut unrat = opts.clone();
                unrat.burndown_mode = BurndownMode::QueuePlanTask;
                let mut r_un = PropRunner::new(Vec::new());
                prop_assert!(execute_babl_f_backtest_with_ports(&unrat, &mut r_un, &clock, &temp_id).is_err());

                let mut r_oid = PropRunner::new(vec![PropRunner::ok("bad-oid")]);
                prop_assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_oid, &clock, &temp_id).is_err());
                let mut r_rev_fail = PropRunner::new(vec![PropRunner::fail(128, "", "rev")]);
                prop_assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_rev_fail, &clock, &temp_id).is_err());

                // Invalid bins, invalid rule prefix, empty summary, huge paths, target file blocker, slow clock, overflow log, unwritable log
                let mut r_idle = PropRunner::new(Vec::new());
                let bad_bins = BacktestRuntimeBins { cargo: "", ..BacktestRuntimeBins::DEFAULT };
                let bad_prefix =
                    BacktestRuntimeBins { rule_prefix: "bad\nprefix", ..BacktestRuntimeBins::DEFAULT };
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &opts,
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        bad_bins,
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &opts,
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        bad_prefix,
                    )
                    .is_err()
                );
                if let (Ok(programs), Ok(rid)) = (
                    BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                    RuleId::try_new("rule:p".to_owned()),
                ) {
                    prop_assert!(build_backtest_event_from_summary(&opts, &rid, true, 0, String::new()).is_err());
                    let huge = PathBuf::from("a".repeat(4080));
                    let mut cleaned = 0u32;
                    prop_assert!(prepare_isolated_target_dir(&huge, &opts.fix_commit, &temp_id).is_err());
                    prop_assert!(
                        evaluate_commit_in_detached_worktree(
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            &programs,
                            &opts.repo_path,
                            &huge,
                            &wd,
                            "pre",
                            &opts.fix_commit,
                            opts.detector_kind,
                            &opts.candidate,
                            opts.timeout_secs,
                            &mut cleaned,
                        )
                        .is_err()
                    );
                    prop_assert!(
                        execute_draft_branch_burndown(
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            &programs,
                            &opts,
                            &rid,
                            &huge,
                            &wd,
                            "draft/long",
                            &mut cleaned,
                        )
                        .is_err()
                    );
                }

                let tblk_sc = dir.join("tblk-sc");
                drop(fs::create_dir_all(&tblk_sc));
                if let (Some(nz10), Ok(sc_w)) = (
                    NonZeroU32::new(10),
                    WatchScratchDir::try_new(tblk_sc.to_string_lossy().into_owned()),
                ) {
                    let tid10 = ManualTempIdPort::new(dir.clone(), nz10);
                    drop(fs::write(
                        tblk_sc.join(format!("{BACKTEST_TARGET_PREFIX}{}-10-1", &FIX_OID[..12])),
                        "blk",
                    ));
                    let mut topts = opts.clone();
                    topts.scratch_dir = Some(sc_w);
                    let mut r_t = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                    prop_assert!(execute_babl_f_backtest_with_ports(&topts, &mut r_t, &clock, &tid10).is_err());
                }

                let slow_clock = PropStepClock::new(u64::from(MAX_FOOTPRINT_RUNTIME_MS) + 1);
                let mut r_slow = PropRunner::new(vec![
                    PropRunner::ok(PARENT_OID),
                    PropRunner::ok(""),
                    PropRunner::clippy_hit(),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::env(0, "", ""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                ]);
                prop_assert!(execute_babl_f_backtest_with_ports(&opts, &mut r_slow, &slow_clock, &temp_id).is_err());

                let ov_p = dir.join("ov.jsonl");
                let _ = seed_overflow_file(&ov_p);
                if let Ok(ov_sig) = SignalLogPath::try_new(ov_p.to_string_lossy().into_owned()) {
                    let mut ov_o = opts.clone();
                    ov_o.signal_log = Some(ov_sig);
                    let mut r_ov = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(execute_babl_f_backtest_with_ports(&ov_o, &mut r_ov, &clock, &temp_id).is_err());
                }

                let blocker = dir.join("blk");
                drop(fs::write(&blocker, "x"));
                let locked_sig = dir.join("locked-sig.jsonl");
                drop(fs::write(&locked_sig, ""));
                if let Ok(lock_f) = fs::OpenOptions::new().read(true).append(true).open(&locked_sig)
                    && let Ok(held_lock) =
                        symbiote_babl_runner::lock_exclusive_file(lock_f, "prop hold backtest log")
                    && let Ok(unw_sig) =
                        SignalLogPath::try_new(locked_sig.to_string_lossy().into_owned())
                {
                    let mut unw_o = opts.clone();
                    unw_o.signal_log = Some(unw_sig);
                    let mut r_unw = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(execute_babl_f_backtest_with_ports(&unw_o, &mut r_unw, &clock, &temp_id).is_err());
                    drop(held_lock);
                }

                if let Ok(bw) = WatchScratchDir::try_new(blocker.to_string_lossy().into_owned()) {
                    let mut bo = opts.clone();
                    bo.scratch_dir = Some(bw);
                    let mut r = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                    prop_assert!(execute_babl_f_backtest_with_ports(&bo, &mut r, &clock, &temp_id).is_err());
                }

                // Invalid default scratch_dir from TempIdPort and oversized relative scratch_dir
                let mut bad_def = opts.clone();
                bad_def.scratch_dir = None;
                let bad_tid = ManualTempIdPort::new(PathBuf::from("bad\ndir"), NonZeroU32::MIN);
                let mut r_bad_tid = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                prop_assert!(
                    execute_babl_f_backtest_with_ports(&bad_def, &mut r_bad_tid, &clock, &bad_tid)
                        .is_err()
                );
                if let Ok(over_rel) = WatchScratchDir::try_new("a".repeat(4096)) {
                    let mut over_o = opts.clone();
                    over_o.scratch_dir = Some(over_rel);
                    let mut r_over = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                    prop_assert!(
                        execute_babl_f_backtest_with_ports(&over_o, &mut r_over, &clock, &temp_id)
                            .is_err()
                    );
                }

                // Relative scratch_dir with external repo unifies git worktree, CARGO_TARGET_DIR, working_dir, and cleanup
                {
                    struct PropPlacedRunner {
                        inner: PropRunner,
                        repo: PathBuf,
                        added: Vec<String>,
                        removed: Vec<String>,
                        working_dirs: Vec<(String, bool)>,
                        target_dirs: Vec<(String, bool)>,
                    }

                    impl ProcessRunner for PropPlacedRunner {
                        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                            let args: Vec<&str> =
                                spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
                            match args.as_slice() {
                                ["-C", _, "worktree", "add", "--detach", path, _] => {
                                    self.added.push((*path).to_owned());
                                    drop(fs::create_dir_all(self.repo.join(path)));
                                    return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
                                }
                                ["-C", _, "worktree", "remove", "--force", "--force", path] => {
                                    self.removed.push((*path).to_owned());
                                    return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
                                }
                                ["-C", _, "worktree", "prune"] => {
                                    return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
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
                            if let Some(d) = spec.working_dir.as_ref() {
                                let s = d.as_str().to_owned();
                                self.working_dirs.push((s.clone(), std::path::Path::new(&s).is_dir()));
                            }
                            if let SharedBuildCacheMode::SharedTargetDir(t) = env.build_cache() {
                                let s = t.as_str().to_owned();
                                self.target_dirs.push((s.clone(), std::path::Path::new(&s).is_dir()));
                            }
                            self.inner.run_with_env_policy(spec, env, timeout, budget_ms, cancelled)
                        }
                    }

                    let seq = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                    let rel_sc = format!("target/backtest-prop-rel-{}-{seq}", std::process::id());
                    if let (Ok(abs_sc), Ok(rel_w)) = (
                        std::path::absolute(std::path::Path::new(&rel_sc)),
                        WatchScratchDir::try_new(rel_sc),
                    ) {
                        drop(fs::remove_dir_all(&abs_sc));
                        let mut rel_opts = opts.clone();
                        rel_opts.scratch_dir = Some(rel_w);
                        let mut pr = PropPlacedRunner {
                            inner: PropRunner::new(vec![
                                PropRunner::ok(PARENT_OID),
                                PropRunner::clippy_hit(),
                                PropRunner::env(0, "ok", ""),
                            ]),
                            repo: dir.clone(),
                            added: Vec::new(),
                            removed: Vec::new(),
                            working_dirs: Vec::new(),
                            target_dirs: Vec::new(),
                        };
                        let res = execute_babl_f_backtest_with_ports(
                            &rel_opts,
                            &mut pr,
                            &clock,
                            &temp_id,
                        );
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(pr.added.len(), 2);
                        prop_assert_eq!(pr.removed, pr.added.clone());
                        for (idx, wt) in pr.added.iter().enumerate() {
                            prop_assert!(std::path::Path::new(wt).is_absolute());
                            prop_assert!(std::path::Path::new(wt).starts_with(&abs_sc));
                            prop_assert!(!std::path::Path::new(wt).exists());
                            prop_assert_eq!(pr.working_dirs.get(idx), Some(&(wt.clone(), true)));
                        }
                        prop_assert_eq!(pr.target_dirs.len(), 2);
                        for (t, existed) in &pr.target_dirs {
                            prop_assert!(*existed);
                            prop_assert!(std::path::Path::new(t).is_absolute());
                            prop_assert!(std::path::Path::new(t).starts_with(&abs_sc));
                            prop_assert!(!std::path::Path::new(t).exists());
                        }
                        drop(fs::remove_dir_all(&abs_sc));
                    }
                }

                for fail_script in [
                    vec![PropRunner::ok(PARENT_OID), PropRunner::fail(128, "", "wt")],
                    vec![PropRunner::ok(PARENT_OID), PropRunner::ok(""), PropStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed("e".to_owned()))))],
                    vec![PropRunner::ok(PARENT_OID), PropRunner::ok(""), PropStep::Env(Ok(None))],
                    vec![PropRunner::ok(PARENT_OID), PropRunner::ok(""), PropRunner::clippy_hit(), PropRunner::ok(""), PropRunner::ok(""), PropRunner::fail(128, "", "post")],
                ] {
                    let mut r = PropRunner::new(fail_script);
                    prop_assert!(execute_babl_f_backtest_with_ports(&opts, &mut r, &clock, &temp_id).is_err());
                }
            }
        }

        // BurndownReport serde roundtrip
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
        if let Ok(json) = serde_json::to_string(&rep) {
            prop_assert_eq!(serde_json::from_str::<BurndownReport>(&json).ok(), Some(rep));
        }

        drop(fs::remove_dir_all(&dir));
    }
}

mod execute_babl_f_backtest_with_programs {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn covers_programs_repo_isolated_scratch_burndown_and_errors(
            explicit_scratch in any::<bool>(),
            explicit_log in any::<bool>(),
        ) {
            let dir = fresh_prop_dir("rti-exec-prog");
            let clock = ManualClock::new();
            let Some(nz) = NonZeroU32::new(41) else {
                prop_assert!(false);
                return Ok(());
            };
            let temp_id = ManualTempIdPort::new(dir.clone(), nz);
            let repo_dir = dir.join("repo");
            drop(fs::create_dir_all(repo_dir.join(".git")));

            if let (Ok(fix_commit), Ok(candidate), Ok(repo_path), Ok(sig_path), Ok(sc_w)) = (
                GitOid::try_new(FIX_OID),
                CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                WatchRepoPath::try_new(repo_dir.to_string_lossy().into_owned()),
                SignalLogPath::try_new(dir.join("sig.jsonl").to_string_lossy().into_owned()),
                WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()),
            ) {
                let base = BablFBacktestOptions {
                    fix_commit,
                    candidate,
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    rule_id: None,
                    repo_path,
                    scratch_dir: Some(sc_w.clone()),
                    signal_log: Some(sig_path),
                    timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                    stratum: WorkStratum::L2,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    burndown_mode: BurndownMode::Disabled,
                    plan_file: None,
                    draft_branch: None,
                    autofix_tool: None,
                    format: OutputFormat::Json,
                };

                // Invalid bins and rule prefix
                let mut r_idle = PropRunner::new(Vec::new());
                let bad_cargo = BacktestRuntimeBins { cargo: "", ..BacktestRuntimeBins::DEFAULT };
                let bad_prefix = BacktestRuntimeBins { rule_prefix: "bad\nprefix", ..BacktestRuntimeBins::DEFAULT };
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &base,
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        bad_cargo,
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &base,
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        bad_prefix,
                    )
                    .is_err()
                );

                // All 4 combinations of explicit_scratch x explicit_log
                let mut combo = base.clone();
                if !explicit_scratch {
                    combo.scratch_dir = None;
                }
                if !explicit_log {
                    combo.signal_log = None;
                }
                let mut steps = Vec::new();
                if explicit_log {
                    steps.push(PropRunner::ok(PARENT_OID));
                    if !explicit_scratch {
                        steps.push(PropRunner::ok(".git\n"));
                    }
                } else {
                    steps.push(PropRunner::ok(".git\n"));
                    steps.push(PropRunner::ok(PARENT_OID));
                }
                steps.extend([
                    PropRunner::ok(""),
                    PropRunner::clippy_hit(),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::env(0, "ok", ""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                ]);
                let mut r_combo = PropRunner::new(steps);
                let out = execute_babl_f_backtest_with_programs(
                    &combo,
                    &mut r_combo,
                    &clock,
                    &temp_id,
                    BacktestRuntimeBins::DEFAULT,
                );
                prop_assert!(out.is_ok());
                if !explicit_scratch
                    && let Ok(common) = CommonGitDir::try_new(
                        repo_dir.join(".git").to_string_lossy().into_owned(),
                    )
                {
                    prop_assert!(
                        dir.join(BACKTEST_SCRATCH_ROOT_DIR_NAME)
                            .join(scratch_dir_key(&common))
                            .is_dir()
                    );
                }

                // Ratified QueuePlanTask and DraftBranch + error branches
                let rat_file = dir.join("rat.jsonl");
                let _ = seed_ratified_file(&rat_file, "rule:unwrap");
                if let (Ok(rat_sig), Ok(rat_rule), Ok(safe_br)) = (
                    SignalLogPath::try_new(rat_file.to_string_lossy().into_owned()),
                    RuleId::try_new("rule:unwrap".to_owned()),
                    DraftBranchName::try_new("draft/p".to_owned()),
                ) {
                    let mut q_opts = base.clone();
                    q_opts.signal_log = Some(rat_sig.clone());
                    q_opts.rule_id = Some(rat_rule.clone());
                    q_opts.burndown_mode = BurndownMode::QueuePlanTask;
                    let mut qr = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok("ok"),
                    ]);
                    let expected_task_id = derive_burndown_task_id(&rat_rule);
                    let dup_err = format!("Error: task already exists: {expected_task_id}\n");
                    let q_out = execute_babl_f_backtest_with_programs(
                        &q_opts,
                        &mut qr,
                        &clock,
                        &temp_id,
                        BacktestRuntimeBins::DEFAULT,
                    );
                    prop_assert!(q_out.is_ok());
                    if let Ok(out) = q_out {
                        let expected_plan = repo_dir.join(DEFAULT_BACKTEST_PLAN_FILE);
                        let expected_plan_str = expected_plan.to_string_lossy().into_owned();
                        prop_assert_eq!(
                            out.burndown.plan_file.as_deref(),
                            Some(expected_plan_str.as_str())
                        );
                        prop_assert_eq!(
                            out.burndown.queued_task_id.as_deref(),
                            Some(expected_task_id.as_str())
                        );
                        if let Some(last) = qr.recorded.last() {
                            prop_assert_eq!(last.program.as_str(), "dag-chart");
                            prop_assert_eq!(
                                last.args.as_slice(),
                                &[
                                    "--file".to_owned(),
                                    expected_plan_str,
                                    "add".to_owned(),
                                    "--title".to_owned(),
                                    "Burn down ratified rule rule:unwrap".to_owned(),
                                    "--description".to_owned(),
                                    format!(
                                        "Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {FIX_OID}"
                                    ),
                                    expected_task_id.clone(),
                                ]
                            );
                        }
                    }

                    // Idempotent re-run via dag-chart show when task already exists for same rule & candidate
                    if let Ok(explicit_plan) = PlanPath::try_new("explicit/plan.yaml".to_owned()) {
                        let mut reuse_opts = q_opts.clone();
                        reuse_opts.plan_file = Some(explicit_plan);
                        let show_ok_json = format!(
                            r#"{{"id":"{expected_task_id}","title":"Burn down ratified rule rule:unwrap","description":"Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {PARENT_OID}"}}"#
                        );
                        let mut qr_reuse = PropRunner::new(vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::clippy_hit(),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::fail(1, "", &dup_err),
                            PropRunner::ok(&show_ok_json),
                        ]);
                        let reuse_res = execute_babl_f_backtest_with_programs(
                            &reuse_opts,
                            &mut qr_reuse,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT,
                        );
                        prop_assert!(reuse_res.is_ok());
                        if let Ok(out) = reuse_res {
                            prop_assert_eq!(
                                out.burndown.plan_file.as_deref(),
                                Some("explicit/plan.yaml")
                            );
                        }
                        if let Some(last) = qr_reuse.recorded.last() {
                            prop_assert_eq!(last.program.as_str(), "dag-chart");
                            prop_assert_eq!(
                                last.args.as_slice(),
                                &[
                                    "--file".to_owned(),
                                    "explicit/plan.yaml".to_owned(),
                                    "show".to_owned(),
                                    expected_task_id.clone(),
                                ]
                            );
                        }
                    }

                    // Oversized default plan path fails closed before git runs
                    if let Ok(long_repo) = WatchRepoPath::try_new("r".repeat(4092)) {
                        let mut lr_opts = q_opts.clone();
                        lr_opts.repo_path = long_repo;
                        let mut r_lr = PropRunner::new(Vec::new());
                        prop_assert!(
                            execute_babl_f_backtest_with_programs(
                                &lr_opts,
                                &mut r_lr,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT
                            )
                            .is_err()
                        );
                        prop_assert!(r_lr.recorded.is_empty());
                    }

                    // Draft burn-down without fitting autofix fails closed before git runs
                    if let Ok(draft_branch) = DraftBranchName::try_new("draft/preflight".to_owned()) {
                        let mut bad_draft = q_opts.clone();
                        bad_draft.burndown_mode = BurndownMode::DraftBranch;
                        bad_draft.draft_branch = Some(draft_branch);
                        bad_draft.detector_kind = CandidateDetectorKind::XtaskVerifyCheck;
                        let mut idle_draft = PropRunner::new(Vec::new());
                        prop_assert!(
                            execute_babl_f_backtest_with_programs(
                                &bad_draft,
                                &mut idle_draft,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT
                            )
                            .is_err()
                        );
                        prop_assert!(idle_draft.recorded.is_empty());
                    }

                    // Queue failure paths never append observations to the signal log
                    let log_before_qfail = fs::read_to_string(&rat_file).unwrap_or_default();
                    let q_fail_tails: Vec<Vec<PropStep>> = vec![
                        vec![PropStep::Run(Err(ProcessError::IoFailed("add io".to_owned())))],
                        vec![PropRunner::fail(1, "", "qfail")],
                        vec![
                            PropRunner::fail(1, "", &dup_err),
                            PropRunner::ok(&format!(
                                r#"{{"id":"{expected_task_id}","title":"Different","description":"Different"}}"#
                            )),
                        ],
                        vec![
                            PropRunner::fail(1, "", &dup_err),
                            PropRunner::fail(1, "", "show fail"),
                        ],
                        vec![
                            PropRunner::fail(1, "", &dup_err),
                            PropStep::Run(Err(ProcessError::IoFailed("show io".to_owned()))),
                        ],
                    ];
                    for tail in q_fail_tails {
                        let mut steps = vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::clippy_hit(),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                        ];
                        let expected_dag_calls = tail.len();
                        steps.extend(tail);
                        let mut qf = PropRunner::new(steps);
                        prop_assert!(
                            execute_babl_f_backtest_with_programs(
                                &q_opts,
                                &mut qf,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT
                            )
                            .is_err()
                        );
                        let dag_calls = qf
                            .recorded
                            .iter()
                            .filter(|cmd| cmd.program.as_str() == "dag-chart")
                            .count();
                        prop_assert_eq!(dag_calls, expected_dag_calls);
                        prop_assert_eq!(
                            fs::read_to_string(&rat_file).unwrap_or_default(),
                            log_before_qfail.clone()
                        );
                    }

                    let mut d_opts = base.clone();
                    d_opts.signal_log = Some(rat_sig);
                    d_opts.rule_id = Some(rat_rule);
                    d_opts.burndown_mode = BurndownMode::DraftBranch;
                    d_opts.draft_branch = Some(safe_br);
                    let mut dr = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &d_opts,
                            &mut dr,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_ok()
                    );
                    let log_before_dfail = fs::read_to_string(&rat_file).unwrap_or_default();
                    let mut df = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::fail(128, "", "dfail"),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &d_opts,
                            &mut df,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    prop_assert_eq!(
                        fs::read_to_string(&rat_file).unwrap_or_default(),
                        log_before_dfail
                    );
                }

                // Error paths: default signal_log fail, oversized common dir, dir log, unratified burndown, parent fail, scratch fail, target blocker, eval fail, overflow admit, unwritable log
                let mut nl = base.clone();
                nl.signal_log = None;
                let mut r_nf = PropRunner::new(vec![PropRunner::fail(128, "", "no git")]);
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &nl,
                        &mut r_nf,
                        &clock,
                        &temp_id,
                        BacktestRuntimeBins::DEFAULT
                    )
                    .is_err()
                );
                if let Ok(lr) = WatchRepoPath::try_new("r".repeat(4080)) {
                    let mut lo = nl;
                    lo.repo_path = lr;
                    let mut r_ll = PropRunner::new(vec![PropRunner::ok(&"g".repeat(12))]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &lo,
                            &mut r_ll,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                }
                if let Ok(dp) = SignalLogPath::try_new(dir.to_string_lossy().into_owned()) {
                    let mut dl = base.clone();
                    dl.signal_log = Some(dp);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &dl,
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                }
                let mut unrat = base.clone();
                unrat.burndown_mode = BurndownMode::QueuePlanTask;
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &unrat,
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        BacktestRuntimeBins::DEFAULT
                    )
                    .is_err()
                );
                let mut r_pf = PropRunner::new(vec![PropRunner::fail(128, "", "pf")]);
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &base,
                        &mut r_pf,
                        &clock,
                        &temp_id,
                        BacktestRuntimeBins::DEFAULT
                    )
                    .is_err()
                );
                let blk = dir.join("blk");
                drop(fs::write(&blk, "x"));
                if let Ok(bw) = WatchScratchDir::try_new(blk.to_string_lossy().into_owned()) {
                    let mut bo = base.clone();
                    bo.scratch_dir = Some(bw);
                    let mut r_b = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &bo,
                            &mut r_b,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                }
                let tsc = dir.join("tsc");
                drop(fs::create_dir_all(&tsc));
                if let (Some(nz42), Ok(tsw)) = (
                    NonZeroU32::new(42),
                    WatchScratchDir::try_new(tsc.to_string_lossy().into_owned()),
                ) {
                    let tid42 = ManualTempIdPort::new(dir.clone(), nz42);
                    drop(fs::write(
                        tsc.join(format!("{BACKTEST_TARGET_PREFIX}{}-42-1", &FIX_OID[..12])),
                        "blk",
                    ));
                    let mut to = base.clone();
                    to.scratch_dir = Some(tsw);
                    let mut r_t = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &to,
                            &mut r_t,
                            &clock,
                            &tid42,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                }
                let mut r_evf = PropRunner::new(vec![
                    PropRunner::ok(PARENT_OID),
                    PropRunner::fail(128, "", "wt"),
                ]);
                prop_assert!(
                    execute_babl_f_backtest_with_programs(
                        &base,
                        &mut r_evf,
                        &clock,
                        &temp_id,
                        BacktestRuntimeBins::DEFAULT
                    )
                    .is_err()
                );
                let ov_p = dir.join("ov.jsonl");
                let _ = seed_overflow_file(&ov_p);
                if let Ok(ov_s) = SignalLogPath::try_new(ov_p.to_string_lossy().into_owned()) {
                    let mut ovo = base.clone();
                    ovo.signal_log = Some(ov_s);
                    let mut r_ov = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &ovo,
                            &mut r_ov,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                }
                let locked_sig = dir.join("locked-prog.jsonl");
                drop(fs::write(&locked_sig, ""));
                if let Ok(lock_f) = fs::OpenOptions::new().read(true).append(true).open(&locked_sig)
                    && let Ok(held_lock) = symbiote_babl_runner::lock_exclusive_file(
                        lock_f,
                        "prop hold backtest programs log",
                    )
                    && let Ok(us) =
                        SignalLogPath::try_new(locked_sig.to_string_lossy().into_owned())
                {
                    let mut uo = base.clone();
                    uo.signal_log = Some(us);
                    let mut r_u = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &uo,
                            &mut r_u,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    drop(held_lock);
                }

                // Missing YAML rule file, legacy unhashed rule ID, and explicit candidate mismatch
                if let Ok(missing_yml) = CandidateSpec::try_new("missing.yml".to_owned()) {
                    let mut mo = base.clone();
                    mo.detector_kind = CandidateDetectorKind::AstGrepRule;
                    mo.candidate = missing_yml;
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &mo,
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                }
                let leg_file = dir.join("leg.jsonl");
                let _ = seed_ratified_file(&leg_file, "backtest:clippy_config:clippy-unwrap-used");
                if let (Ok(leg_sig), Ok(leg_rid), Ok(unrat_rid), Ok(draft_br)) = (
                    SignalLogPath::try_new(leg_file.to_string_lossy().into_owned()),
                    RuleId::try_new("backtest:clippy_config:clippy-unwrap-used".to_owned()),
                    RuleId::try_new("rule:other".to_owned()),
                    DraftBranchName::try_new("draft/leg".to_owned()),
                ) {
                    let mut lo = base.clone();
                    lo.signal_log = Some(leg_sig.clone());
                    lo.burndown_mode = BurndownMode::QueuePlanTask;
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &lo,
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    lo.rule_id = Some(leg_rid);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &lo,
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    lo.burndown_mode = BurndownMode::DraftBranch;
                    lo.draft_branch = Some(draft_br);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &lo,
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    let mut uo2 = base.clone();
                    uo2.signal_log = Some(leg_sig.clone());
                    uo2.rule_id = Some(unrat_rid);
                    uo2.burndown_mode = BurndownMode::QueuePlanTask;
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &uo2,
                            &mut r_idle,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    if let Ok(other_cand) = CandidateSpec::try_new("clippy::expect_used".to_owned())
                    {
                        let mut uo3 = base.clone();
                        uo3.signal_log = Some(leg_sig);
                        uo3.candidate = other_cand;
                        uo3.burndown_mode = BurndownMode::QueuePlanTask;
                        prop_assert!(
                            execute_babl_f_backtest_with_programs(
                                &uo3,
                                &mut r_idle,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT
                            )
                            .is_err()
                        );
                    }
                }
                if let Ok(other_c) = CandidateSpec::try_new("$X.unwrap($$$)".to_owned())
                    && let Ok(other_r) = derive_default_rule_id_with_prefix(
                        "backtest",
                        CandidateDetectorKind::AstGrepRule,
                        &other_c,
                    )
                    && let Ok(cur_c) = CandidateSpec::try_new("$X.unwrap()".to_owned())
                {
                    let mis_file = dir.join("mis.jsonl");
                    let _ = seed_ratified_file(&mis_file, other_r.as_str());
                    if let Ok(mis_sig) = SignalLogPath::try_new(mis_file.to_string_lossy().into_owned())
                    {
                        let mut mo = base.clone();
                        mo.signal_log = Some(mis_sig);
                        mo.detector_kind = CandidateDetectorKind::AstGrepRule;
                        mo.candidate = cur_c;
                        mo.rule_id = Some(other_r);
                        mo.burndown_mode = BurndownMode::QueuePlanTask;
                        prop_assert!(
                            execute_babl_f_backtest_with_programs(
                                &mo,
                                &mut r_idle,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT
                            )
                            .is_err()
                        );
                    }
                }

                // Contended lock after worktrees returns SignalLogLocked; mid-run revocation fails burndown.
                let locked_p = dir.join("locked-prop.jsonl");
                drop(fs::write(&locked_p, ""));
                if let Ok(lf) = fs::OpenOptions::new().read(true).append(true).open(&locked_p)
                    && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop bt lock")
                    && let Ok(ls) = SignalLogPath::try_new(locked_p.to_string_lossy().into_owned())
                {
                    let mut lo = base.clone();
                    lo.signal_log = Some(ls);
                    let mut r_l = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    let is_locked = matches!(
                        execute_babl_f_backtest_with_programs(
                            &lo,
                            &mut r_l,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        ),
                        Err(symbiote_babl_runner::RunnerError::SignalLogLocked { .. })
                    );
                    prop_assert!(is_locked);
                    drop(held);
                }

                let rev_p = dir.join("rev-prop.jsonl");
                let _ = seed_ratified_file(&rev_p, "rule:unwrap");
                if let (Ok(rev_sig), Ok(rev_rule)) = (
                    SignalLogPath::try_new(rev_p.to_string_lossy().into_owned()),
                    RuleId::try_new("rule:unwrap".to_owned()),
                ) {
                    struct PropRevoker {
                        inner: PropRunner,
                        path: std::path::PathBuf,
                        done: bool,
                    }
                    impl ProcessRunner for PropRevoker {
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
                            if !self.done {
                                self.done = true;
                                drop(fs::write(&self.path, ""));
                            }
                            self.inner.run_with_env_policy(spec, policy, timeout, inactivity, cancel)
                        }
                    }
                    let mut ro = base.clone();
                    ro.signal_log = Some(rev_sig);
                    ro.rule_id = Some(rev_rule);
                    ro.burndown_mode = BurndownMode::QueuePlanTask;
                    let mut rr = PropRevoker {
                        inner: PropRunner::new(vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::clippy_hit(),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                        ]),
                        path: rev_p,
                        done: false,
                    };
                    let is_rev_err = matches!(
                        execute_babl_f_backtest_with_programs(
                            &ro,
                            &mut rr,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        ),
                        Err(symbiote_babl_runner::RunnerError::InvalidConfig {
                            field: "burndown",
                            ..
                        })
                    );
                    prop_assert!(is_rev_err);
                }

                let sync_p = dir.join("sync-prop.jsonl");
                if let Ok(sync_sig) = SignalLogPath::try_new(sync_p.to_string_lossy().into_owned())
                {
                    let mut so = base.clone();
                    so.signal_log = Some(sync_sig);
                    let mut rs = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    let sync_res = symbiote_runtime::sync_probe::with_sync(
                        std::rc::Rc::new(|_| Err(std::io::Error::other("prop bt sync fail"))),
                        || {
                            execute_babl_f_backtest_with_programs(
                                &so,
                                &mut rs,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT,
                            )
                        },
                    );
                    prop_assert!(sync_res.is_err());
                }

                // Pre-fix and post-fix DidNotRun fail closed without writing signals.
                if let Ok(dnr_sig) =
                    SignalLogPath::try_new(dir.join("dnr.jsonl").to_string_lossy().into_owned())
                {
                    let mut dnr = base;
                    dnr.signal_log = Some(dnr_sig);
                    let mut r_pre_sig = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::env_signaled("killed"),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &dnr,
                            &mut r_pre_sig,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    let mut r_pre_empty = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::env(101, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &dnr,
                            &mut r_pre_empty,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    let mut r_post_err = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(101, "", "compile error"),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &dnr,
                            &mut r_post_err,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_err()
                    );
                    prop_assert!(!dir.join("dnr.jsonl").exists());

                    // Staged AstGrepRule YAML execution, cleanup, and collision refusal.
                    let rule_bytes = "id: unwrap\nlanguage: rust\nseverity: error\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n";
                    drop(fs::write(repo_dir.join("rule.yml"), rule_bytes));
                    let ag_log = dir.join("ag-prop-rat.jsonl");
                    let _ = seed_ratified_file(&ag_log, "rule:ag-prop");
                    if let (
                        Ok(ag_cand),
                        Ok(ag_sig),
                        Ok(ag_sc),
                        Ok(ag_rid),
                        Ok(ag_br),
                        Some(nz77),
                        Some(nz78),
                    ) = (
                        CandidateSpec::try_new("rule.yml".to_owned()),
                        SignalLogPath::try_new(ag_log.to_string_lossy().into_owned()),
                        WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()),
                        RuleId::try_new("rule:ag-prop".to_owned()),
                        DraftBranchName::try_new("draft/ag-prop".to_owned()),
                        NonZeroU32::new(77),
                        NonZeroU32::new(78),
                    ) {
                        let mut ag_opts = dnr.clone();
                        ag_opts.detector_kind = CandidateDetectorKind::AstGrepRule;
                        ag_opts.candidate = ag_cand;
                        ag_opts.scratch_dir = Some(ag_sc);
                        ag_opts.signal_log = Some(ag_sig);
                        ag_opts.rule_id = Some(ag_rid);
                        ag_opts.burndown_mode = BurndownMode::DraftBranch;
                        ag_opts.draft_branch = Some(ag_br);
                        let ag_temp = ManualTempIdPort::new(dir.clone(), nz77);
                        let mut ag_r = PropRunner::new(vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::env(1, "", "Error: 1 error(s) found in code.\n"),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::fail(1, "", ""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "Applied 1 changes\n", ""),
                            PropRunner::ok(" M src/lib.rs\0"),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(FIX_OID),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                        ]);
                        let ag_res = execute_babl_f_backtest_with_programs(
                            &ag_opts,
                            &mut ag_r,
                            &clock,
                            &ag_temp,
                            BacktestRuntimeBins::DEFAULT,
                        );
                        prop_assert!(ag_res.is_ok());

                        let collide_temp = ManualTempIdPort::new(dir.clone(), nz78);
                        let short_oid = &FIX_OID[..12];
                        let colliding = dir
                            .join("sc")
                            .join(format!("{BACKTEST_RULE_STAGE_PREFIX}{short_oid}-78-2"));
                        drop(fs::create_dir_all(&colliding));
                        let mut collide_r = PropRunner::new(vec![PropRunner::ok(PARENT_OID)]);
                        prop_assert!(
                            execute_babl_f_backtest_with_programs(
                                &ag_opts,
                                &mut collide_r,
                                &clock,
                                &collide_temp,
                                BacktestRuntimeBins::DEFAULT,
                            )
                            .is_err()
                        );
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }

        #[test]
        fn formats_unratified_rule_refusals_across_proposal_states(
            reject_open in any::<bool>(),
        ) {
            let dir = fresh_prop_dir("rti-prog-unratified-msg");
            let log_file = dir.join("signals.jsonl");
            if let (Ok(fix_commit), Ok(candidate), Ok(repo_path), Ok(scratch_dir), Ok(signal_log), Ok(rule_id), Some(nz)) = (
                GitOid::try_new(FIX_OID),
                CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                RuleId::try_new("team:prop-unratified-prog".to_owned()),
                NonZeroU32::new(42),
            ) {
                let clock = ManualClock::new();
                let temp_id = ManualTempIdPort::new(dir.clone(), nz);
                let opts = BablFBacktestOptions {
                    fix_commit: fix_commit.clone(),
                    candidate,
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    rule_id: Some(rule_id.clone()),
                    repo_path,
                    scratch_dir: Some(scratch_dir),
                    signal_log: Some(signal_log),
                    timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                    stratum: WorkStratum::L2,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    burndown_mode: BurndownMode::QueuePlanTask,
                    plan_file: None,
                    draft_branch: None,
                    autofix_tool: None,
                    format: OutputFormat::Json,
                };
                let mut runner = PropRunner::new(Vec::new());
                let res_none = execute_babl_f_backtest_with_programs(
                    &opts,
                    &mut runner,
                    &clock,
                    &temp_id,
                    BacktestRuntimeBins::DEFAULT,
                );
                prop_assert!(res_none.is_err());
                if let Err(err) = res_none {
                    prop_assert!(err.to_string().contains("sym babl-f propose --record"));
                }

                if let (Ok(prop_id), Ok(ruling_id), Ok(sum), Ok(rat)) = (
                    EventId::try_new(13, 1),
                    EventId::try_new(14, 1),
                    SignalSummary::try_new("ban unwrap".to_owned()),
                    RationaleText::try_new("rationale".to_owned()),
                ) && let Ok(payload) = ProposalPayload::try_new(
                    rule_id,
                    PreventionLayer::DeterministicTool,
                    None,
                    sum,
                    rat.clone(),
                    None,
                ) && let Ok(prop_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Proposed,
                    commit_oid: fix_commit.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Proposal(payload),
                }) {
                    let mut log = SignalLog::with_defaults();
                    if let Ok(acc_p) = log.admit(prop_id, prop_ev) {
                        let mut content = format!("{}\n", encode_babl_signal_record(&acc_p));
                        if reject_open
                            && let Ok(parents) = CausalParents::try_new(vec![prop_id])
                            && let Ok(r_ev) = SignalEvent::try_new(SignalEventParams {
                                format_version: FormatVersion::V1,
                                source: SignalSource::HumanRuling,
                                stratum: WorkStratum::L2,
                                status: ClaimStatus::Rejected,
                                commit_oid: fix_commit,
                                affected_crates: AffectedCrates::empty(),
                                linked_tags: LinkedTags::empty(),
                                causal_parents: parents,
                                body: SignalBody::HumanRuling(HumanRulingPayload {
                                    target_event: prop_id,
                                    verdict: HumanVerdict::Rejected,
                                    rationale: rat,
                                    trade_off: None,
                                    rule_transitions: None,
                                }),
                            })
                            && let Ok(acc_r) = log.admit(ruling_id, r_ev)
                        {
                            use core::fmt::Write as _;
                            let _ = writeln!(content, "{}", encode_babl_signal_record(&acc_r));
                        }
                        if fs::write(&log_file, content).is_ok() {
                            let res = execute_babl_f_backtest_with_programs(
                                &opts,
                                &mut runner,
                                &clock,
                                &temp_id,
                                BacktestRuntimeBins::DEFAULT,
                            );
                            prop_assert!(res.is_err());
                            if let Err(err) = res {
                                let msg = err.to_string();
                                prop_assert!(msg.contains("13:1"));
                                if reject_open {
                                    prop_assert!(msg.contains("sym babl-f propose --record"));
                                } else {
                                    prop_assert!(msg.contains("sym babl-f decide --target 13:1 --verdict accept"));
                                }
                            }
                        }
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod ratified_candidate_check {
    use super::*;

    mod permits_burndown {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn matches_closed_set_partition(idx in 0usize..4usize) {
                let members = RatifiedCandidateCheck::members();
                let check = members[idx];
                let expected = matches!(
                    check,
                    RatifiedCandidateCheck::Verified
                        | RatifiedCandidateCheck::UnverifiedExplicitRuleId
                );
                prop_assert_eq!(check.permits_burndown(), expected);
            }
        }
    }

    mod is_candidate_verified {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn true_iff_verified(idx in 0usize..4usize) {
                let members = RatifiedCandidateCheck::members();
                let check = members[idx];
                prop_assert_eq!(
                    check.is_candidate_verified(),
                    check == RatifiedCandidateCheck::Verified
                );
                if check.is_candidate_verified() {
                    prop_assert!(check.permits_burndown());
                }
            }
        }
    }
}

mod candidate_short_digest_hex {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn injective_and_matches_independent_sha256(
            kind_idx in 0usize..4usize,
            body in "[a-zA-Z0-9_.$()]{1,32}",
            file_bytes in proptest::option::of(proptest::collection::vec(any::<u8>(), 0..32)),
        ) {
            let kinds = CandidateDetectorKind::members();
            let kind = kinds[kind_idx];
            let other_kind = kinds[(kind_idx + 1) % kinds.len()];
            if let (Ok(spec), Ok(spec2)) = (
                CandidateSpec::try_new(body.clone()),
                CandidateSpec::try_new(format!("{body}!")),
            ) {
                let digest = candidate_short_digest_hex(kind, &spec, file_bytes.as_deref());
                prop_assert_eq!(digest.len(), BACKTEST_SHORT_DIGEST_HEX_LEN);
                prop_assert!(digest.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')));
                prop_assert_eq!(
                    &digest,
                    &candidate_short_digest_hex(kind, &spec, file_bytes.as_deref())
                );
                prop_assert_ne!(
                    &digest,
                    &candidate_short_digest_hex(kind, &spec2, file_bytes.as_deref())
                );
                prop_assert_ne!(
                    &digest,
                    &candidate_short_digest_hex(other_kind, &spec, file_bytes.as_deref())
                );
                let alt_bytes = match &file_bytes {
                    None => Some(Vec::new()),
                    Some(b) => {
                        let mut v = b.clone();
                        v.push(0x42);
                        Some(v)
                    }
                };
                prop_assert_ne!(
                    &digest,
                    &candidate_short_digest_hex(kind, &spec, alt_bytes.as_deref())
                );

                let mut preimage = Vec::new();
                preimage.extend_from_slice(b"symbiote-backtest-candidate-v1\0");
                preimage.extend_from_slice(&(kind.as_str().len() as u64).to_be_bytes());
                preimage.extend_from_slice(kind.as_str().as_bytes());
                preimage.extend_from_slice(&(spec.as_str().len() as u64).to_be_bytes());
                preimage.extend_from_slice(spec.as_str().as_bytes());
                match &file_bytes {
                    None => preimage.push(0),
                    Some(b) => {
                        preimage.push(1);
                        preimage.extend_from_slice(&(b.len() as u64).to_be_bytes());
                        preimage.extend_from_slice(b);
                    }
                }
                prop_assert_eq!(digest, &symbiote_kernel::sha256_hex(&preimage)[..16]);
            }
        }
    }
}

mod read_candidate_rule_file_bytes {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn reads_present_files_returns_none_inline_and_fails_missing_yaml(
            content in proptest::collection::vec(any::<u8>(), 0..32),
            use_yaml_ext in any::<bool>(),
        ) {
            let dir = fresh_prop_dir("read-rf");
            let ext = if use_yaml_ext { "yaml" } else { "yml" };
            let rel_name = format!("rule.{ext}");
            let full_path = dir.join(&rel_name);
            let plain_path = dir.join("custom.rule");
            drop(fs::write(&full_path, &content));
            drop(fs::write(&plain_path, &content));
            if let (Ok(repo), Ok(rel_spec), Ok(abs_spec), Ok(plain_spec), Ok(inline_spec), Ok(missing_spec)) = (
                WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                CandidateSpec::try_new(rel_name),
                CandidateSpec::try_new(full_path.to_string_lossy().into_owned()),
                CandidateSpec::try_new("custom.rule".to_owned()),
                CandidateSpec::try_new("$X.unwrap()".to_owned()),
                CandidateSpec::try_new(format!("absent.{ext}")),
            ) {
                prop_assert_eq!(
                    read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &rel_spec).ok(),
                    Some(Some(content.clone()))
                );
                prop_assert_eq!(
                    read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &abs_spec).ok(),
                    Some(Some(content.clone()))
                );
                prop_assert_eq!(
                    read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::ClippyConfig, &plain_spec).ok(),
                    Some(Some(content))
                );
                prop_assert_eq!(
                    read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &inline_spec).ok(),
                    Some(None)
                );
                prop_assert_eq!(
                    read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::ClippyConfig, &missing_spec).ok(),
                    Some(None)
                );
                let missing_is_invalid = matches!(
                    read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &missing_spec),
                    Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                        field: "candidate",
                        ..
                    })
                );
                prop_assert!(missing_is_invalid);
                let dir_rule = dir.join(format!("dir_rule.{ext}"));
                drop(fs::create_dir_all(&dir_rule));
                if let Ok(dir_spec) = CandidateSpec::try_new(format!("dir_rule.{ext}")) {
                    let dir_is_invalid = matches!(
                        read_candidate_rule_file_bytes(&repo, CandidateDetectorKind::AstGrepRule, &dir_spec),
                        Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                            field: "candidate",
                            ..
                        })
                    );
                    prop_assert!(dir_is_invalid);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let locked = dir.join(format!("locked.{ext}"));
                    drop(fs::write(&locked, b"id: x\n"));
                    if fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).is_ok()
                        && let Ok(locked_spec) = CandidateSpec::try_new(format!("locked.{ext}"))
                    {
                        let res = read_candidate_rule_file_bytes(
                            &repo,
                            CandidateDetectorKind::AstGrepRule,
                            &locked_spec,
                        );
                        drop(fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)));
                        prop_assert!(res.is_err());
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod derive_default_rule_id_with_content {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn bounded_and_collision_free_across_patterns_long_specs_and_file_bytes(
            kind_idx in 0usize..4usize,
            base in "[a-zA-Z0-9]{1,80}",
            bytes_a in proptest::collection::vec(any::<u8>(), 0..16),
        ) {
            let kinds = CandidateDetectorKind::members();
            let kind = kinds[kind_idx];
            let mut bytes_b = bytes_a.clone();
            bytes_b.push(0x7f);
            if let (Ok(s1), Ok(s2), Ok(long1), Ok(long2)) = (
                CandidateSpec::try_new(format!("{base}()")),
                CandidateSpec::try_new(format!("{base}($$$)")),
                CandidateSpec::try_new(format!("{}1", "a".repeat(BACKTEST_RULE_ID_SLUG_MAX_LEN + 10))),
                CandidateSpec::try_new(format!("{}2", "a".repeat(BACKTEST_RULE_ID_SLUG_MAX_LEN + 10))),
            ) {
                let r1 = derive_default_rule_id_with_content("backtest", kind, &s1, None);
                let r2 = derive_default_rule_id_with_content("backtest", kind, &s2, None);
                let rf_a = derive_default_rule_id_with_content("backtest", kind, &s1, Some(&bytes_a));
                let rf_b = derive_default_rule_id_with_content("backtest", kind, &s1, Some(&bytes_b));
                let rl1 = derive_default_rule_id_with_content("backtest", kind, &long1, None);
                let rl2 = derive_default_rule_id_with_content("backtest", kind, &long2, None);
                prop_assert!(r1.is_ok() && r2.is_ok() && rf_a.is_ok() && rf_b.is_ok() && rl1.is_ok() && rl2.is_ok());
                prop_assert_ne!(r1.clone().ok(), r2.ok());
                prop_assert_ne!(rf_a.ok(), rf_b.ok());
                prop_assert_ne!(rl1.ok(), rl2.ok());
                if let Ok(ok_r1) = r1 {
                    let expected_digest = candidate_short_digest_hex(kind, &s1, None);
                    let expected_prefix = format!("backtest:{}:", kind.as_str());
                    let expected_suffix = format!("-{expected_digest}");
                    prop_assert!(ok_r1.as_str().starts_with(&expected_prefix));
                    prop_assert!(ok_r1.as_str().ends_with(&expected_suffix));
                    prop_assert!(ok_r1.as_str().len() <= 128);
                }
                prop_assert!(
                    derive_default_rule_id_with_content("bad\nprefix", kind, &s1, None).is_err()
                );
            }
        }
    }
}

mod derive_default_rule_id_with_prefix {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn agrees_with_none_content_and_separates_patterns_and_kinds(
            kind_idx in 0usize..4usize,
            stem in "[a-zA-Z0-9_]{1,32}",
        ) {
            let kinds = CandidateDetectorKind::members();
            let kind = kinds[kind_idx];
            let other_kind = kinds[(kind_idx + 1) % kinds.len()];
            if let (Ok(p1), Ok(p2)) = (
                CandidateSpec::try_new(format!("${stem}.unwrap()")),
                CandidateSpec::try_new(format!("${stem}.unwrap($$$)")),
            ) {
                let r1 = derive_default_rule_id_with_prefix("backtest", kind, &p1);
                let r2 = derive_default_rule_id_with_prefix("backtest", kind, &p2);
                let r_other = derive_default_rule_id_with_prefix("backtest", other_kind, &p1);
                prop_assert_eq!(
                    r1.clone().ok(),
                    derive_default_rule_id_with_content("backtest", kind, &p1, None).ok()
                );
                prop_assert_ne!(r1.clone().ok(), r2.ok());
                prop_assert_ne!(r1.ok(), r_other.ok());
                prop_assert!(
                    derive_default_rule_id_with_prefix("bad\nprefix", kind, &p1).is_err()
                );
            }
        }
    }
}

mod derive_burndown_task_id {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn bounded_and_collision_free_across_punctuation_and_long_rules(
            stem in "[a-z0-9]{1,60}",
        ) {
            let long_prefix = "a".repeat(BURNDOWN_TASK_ID_SLUG_MAX_LEN + 8);
            if let (Ok(r1), Ok(r2), Ok(l1), Ok(l2)) = (
                RuleId::try_new(format!("rule:{stem}")),
                RuleId::try_new(format!("rule/{stem}")),
                RuleId::try_new(format!("{long_prefix}1")),
                RuleId::try_new(format!("{long_prefix}2")),
            ) {
                let t1 = derive_burndown_task_id(&r1);
                let t2 = derive_burndown_task_id(&r2);
                let tl1 = derive_burndown_task_id(&l1);
                let tl2 = derive_burndown_task_id(&l2);
                prop_assert!(t1.starts_with("T-BURNDOWN-"));
                prop_assert!(t1.len() <= 128 && tl1.len() <= 128);
                prop_assert_ne!(&t1, &t2);
                prop_assert_ne!(&tl1, &tl2);
                let mut preimage = Vec::new();
                preimage.extend_from_slice(b"symbiote-burndown-task-v1\0");
                preimage.extend_from_slice(r1.as_str().as_bytes());
                let expected_hex =
                    symbiote_kernel::sha256_hex(&preimage)[..16].to_ascii_uppercase();
                let expected_suffix = format!("-{expected_hex}");
                prop_assert!(t1.ends_with(&expected_suffix));

                let short_stem = &stem[..stem.len().min(16)];
                if let (Ok(r_edges), Ok(r_punct)) = (
                    RuleId::try_new(format!("rule::{short_stem}:")),
                    RuleId::try_new("---".to_owned()),
                ) {
                    let t_edges = derive_burndown_task_id(&r_edges);
                    let t_punct = derive_burndown_task_id(&r_punct);
                    let mut edges_preimage = Vec::new();
                    edges_preimage.extend_from_slice(b"symbiote-burndown-task-v1\0");
                    edges_preimage.extend_from_slice(r_edges.as_str().as_bytes());
                    let edges_hex =
                        symbiote_kernel::sha256_hex(&edges_preimage)[..16].to_ascii_uppercase();
                    let expected_edges = format!(
                        "T-BURNDOWN-RULE-{}-{edges_hex}",
                        short_stem.to_ascii_uppercase()
                    );
                    prop_assert_eq!(&t_edges, &expected_edges);
                    prop_assert!(!t_edges.contains("--"), "{t_edges}");
                    prop_assert!(t_punct.starts_with("T-BURNDOWN-CANDIDATE-"));
                    prop_assert!(!t_punct.contains("--"), "{t_punct}");
                }
            }
        }
    }
}

mod verify_ratified_rule_candidate {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn classifies_verified_unverified_legacy_and_mismatch_faithfully(
            kind_idx in 0usize..4usize,
            stem in "[a-z0-9]{1,20}",
        ) {
            let kinds = CandidateDetectorKind::members();
            let kind = kinds[kind_idx];
            let other_kind = kinds[(kind_idx + 1) % kinds.len()];
            if let (Ok(cand_a), Ok(cand_b), Ok(custom), Ok(other_custom), Ok(oid)) = (
                CandidateSpec::try_new(format!("${stem}.unwrap()")),
                CandidateSpec::try_new(format!("${stem}.unwrap($$$)")),
                RuleId::try_new(format!("custom:{stem}")),
                RuleId::try_new(format!("custom:other-{stem}")),
                GitOid::try_new(FIX_OID),
            ) {
                let digest_a = candidate_short_digest_hex(kind, &cand_a, None);
                let digest_b = candidate_short_digest_hex(kind, &cand_b, None);
                if let (Ok(def_a), Ok(def_b), Ok(leg), Ok(bad_hex), Ok(upper_hex), Ok(short_hex), Ok(no_dash)) = (
                    derive_default_rule_id_with_content("backtest", kind, &cand_a, None),
                    derive_default_rule_id_with_content("backtest", kind, &cand_b, None),
                    RuleId::try_new(format!("backtest:{}:{stem}", kind.as_str())),
                    RuleId::try_new(format!("backtest:{}:{stem}-zzzzzzzzzzzzzzzz", kind.as_str())),
                    RuleId::try_new(format!("backtest:{}:{stem}-0123456789ABCDEF", kind.as_str())),
                    RuleId::try_new(format!("backtest:{}:{stem}-0123456789abcde", kind.as_str())),
                    RuleId::try_new(format!("backtest:{}:nodash", kind.as_str())),
                ) {
                    let empty = SignalLog::with_defaults();
                    prop_assert_eq!(
                        verify_ratified_rule_candidate(&empty, "backtest", &def_a, kind, &cand_a, None),
                        RatifiedCandidateCheck::Verified
                    );
                    prop_assert_eq!(
                        verify_ratified_rule_candidate(&empty, "backtest", &def_b, kind, &cand_a, None),
                        RatifiedCandidateCheck::CandidateMismatch
                    );
                    for l in [&leg, &bad_hex, &upper_hex, &short_hex, &no_dash] {
                        prop_assert_eq!(
                            verify_ratified_rule_candidate(&empty, "backtest", l, kind, &cand_a, None),
                            RatifiedCandidateCheck::LegacyUnhashedRuleId
                        );
                    }
                    prop_assert_eq!(
                        verify_ratified_rule_candidate(&empty, "backtest", &custom, kind, &cand_a, None),
                        RatifiedCandidateCheck::UnverifiedExplicitRuleId
                    );

                    // Proposal with matching digest vs mismatched digest/kind
                    if let (Ok(p1), Ok(r1), Ok(p2), Ok(r2), Ok(o1), Ok(o2), Ok(o3), Ok(o4)) = (
                        EventId::try_new(13, 1),
                        EventId::try_new(14, 1),
                        EventId::try_new(13, 2),
                        EventId::try_new(14, 2),
                        EventId::try_new(15, 1),
                        EventId::try_new(15, 2),
                        EventId::try_new(15, 3),
                        EventId::try_new(15, 4),
                    ) {
                        let make_prop = |rid: RuleId, sum: String, rat: String| {
                            let pl = ProposalPayload::try_new(
                                rid,
                                PreventionLayer::DeterministicTool,
                                None,
                                SignalSummary::try_new(sum).ok()?,
                                RationaleText::try_new(rat).ok()?,
                                None,
                            )
                            .ok()?;
                            SignalEvent::try_new(SignalEventParams {
                                format_version: FormatVersion::V1,
                                source: SignalSource::StaticVerify,
                                stratum: WorkStratum::L2,
                                status: ClaimStatus::Proposed,
                                commit_oid: oid.clone(),
                                affected_crates: AffectedCrates::empty(),
                                linked_tags: LinkedTags::empty(),
                                causal_parents: CausalParents::empty(),
                                body: SignalBody::Proposal(pl),
                            })
                            .ok()
                        };
                        let make_ruling = |target: EventId| {
                            SignalEvent::try_new(SignalEventParams {
                                format_version: FormatVersion::V1,
                                source: SignalSource::HumanRuling,
                                stratum: WorkStratum::L2,
                                status: ClaimStatus::Accepted,
                                commit_oid: oid.clone(),
                                affected_crates: AffectedCrates::empty(),
                                linked_tags: LinkedTags::empty(),
                                causal_parents: CausalParents::try_new(vec![target]).ok()?,
                                body: SignalBody::HumanRuling(HumanRulingPayload {
                                    target_event: target,
                                    verdict: HumanVerdict::Accepted,
                                    rationale: RationaleText::try_new("ok".to_owned()).ok()?,
                                    trade_off: None,
                                    rule_transitions: None,
                                }),
                            })
                            .ok()
                        };
                        let make_obs = |rid: RuleId, sum: String| {
                            Some(build_backtest_signal_event(symbiote_babl::BacktestEventParams {
                                fix_commit: oid.clone(),
                                detector_kind: kind,
                                rule_id: rid,
                                stratum: WorkStratum::L2,
                                pre_fix_caught: true,
                                post_fix_false_positives: 0,
                                summary: SignalSummary::try_new(sum).ok()?,
                                affected_crates: AffectedCrates::empty(),
                                linked_tags: LinkedTags::empty(),
                                causal_parents: CausalParents::empty(),
                            }))
                        };

                        // Proposal summary digest match & mismatch
                        let mut log_prop = SignalLog::with_defaults();
                        if let (Some(ep_o), Some(er_o), Some(ep), Some(er)) = (
                            make_prop(other_custom.clone(), "other".to_owned(), "r".to_owned()),
                            make_ruling(p1),
                            make_prop(
                                custom.clone(),
                                format!("kind={} candidate_digest={digest_a}.", kind.as_str()),
                                "rat".to_owned(),
                            ),
                            make_ruling(p2),
                        ) {
                            drop(log_prop.admit(p1, ep_o));
                            drop(log_prop.admit(r1, er_o));
                            drop(log_prop.admit(p2, ep));
                            drop(log_prop.admit(r2, er));
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_prop, "backtest", &custom, kind, &cand_a, None),
                                RatifiedCandidateCheck::Verified
                            );
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_prop, "backtest", &custom, kind, &cand_b, None),
                                RatifiedCandidateCheck::CandidateMismatch
                            );
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_prop, "backtest", &custom, other_kind, &cand_a, None),
                                RatifiedCandidateCheck::CandidateMismatch
                            );
                        }

                        // Proposal rationale mismatch
                        let mut log_rat = SignalLog::with_defaults();
                        if let (Some(ep), Some(er)) = (
                            make_prop(
                                custom.clone(),
                                "propose".to_owned(),
                                format!("candidate_digest={digest_b}"),
                            ),
                            make_ruling(p1),
                        ) {
                            drop(log_rat.admit(p1, ep));
                            drop(log_rat.admit(r1, er));
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_rat, "backtest", &custom, kind, &cand_a, None),
                                RatifiedCandidateCheck::CandidateMismatch
                            );
                        }

                        // Pre-ratification observation match & post-ratification poisoning ignored
                        let mut log_obs = SignalLog::with_defaults();
                        let plain_ev = SignalSummary::try_new("plain".to_owned()).ok().and_then(|summary| {
                            SignalEvent::try_new(SignalEventParams {
                                format_version: FormatVersion::V1,
                                source: SignalSource::StaticVerify,
                                stratum: WorkStratum::L2,
                                status: ClaimStatus::Observed,
                                commit_oid: oid.clone(),
                                affected_crates: AffectedCrates::empty(),
                                linked_tags: LinkedTags::empty(),
                                causal_parents: CausalParents::empty(),
                                body: SignalBody::Observation(symbiote_babl::ObservationPayload {
                                    summary,
                                    target_layer: None,
                                    witness: None,
                                }),
                            })
                            .ok()
                        });
                        if let (Some(pe), Some(ob_other), Some(ob_match), Some(ep), Some(er), Some(ob_post)) = (
                            plain_ev,
                            make_obs(other_custom, format!("kind={} candidate_digest={digest_b}", kind.as_str())),
                            make_obs(custom.clone(), format!("kind={} candidate_digest={digest_a}", kind.as_str())),
                            make_prop(custom.clone(), "ban kind= candidate_digest=".to_owned(), "r".to_owned()),
                            make_ruling(p1),
                            make_obs(custom.clone(), format!("kind={} candidate_digest={digest_b}", kind.as_str())),
                        ) {
                            drop(log_obs.admit(o1, pe));
                            drop(log_obs.admit(o2, ob_other));
                            drop(log_obs.admit(o3, ob_match));
                            drop(log_obs.admit(p1, ep));
                            drop(log_obs.admit(r1, er));
                            drop(log_obs.admit(o4, ob_post));
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_obs, "backtest", &custom, kind, &cand_a, None),
                                RatifiedCandidateCheck::Verified
                            );
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_obs, "backtest", &custom, kind, &cand_b, None),
                                RatifiedCandidateCheck::CandidateMismatch
                            );
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_obs, "backtest", &custom, kind, &cand_a, Some(b"x")),
                                RatifiedCandidateCheck::CandidateMismatch
                            );
                        }

                        // Unbound custom rule -> UnverifiedExplicitRuleId
                        let mut log_unb = SignalLog::with_defaults();
                        if let (Some(ep), Some(er)) = (
                            make_prop(custom.clone(), "ban".to_owned(), "r".to_owned()),
                            make_ruling(p1),
                        ) {
                            drop(log_unb.admit(p1, ep));
                            drop(log_unb.admit(r1, er));
                            prop_assert_eq!(
                                verify_ratified_rule_candidate(&log_unb, "backtest", &custom, kind, &cand_a, None),
                                RatifiedCandidateCheck::UnverifiedExplicitRuleId
                            );
                        }
                    }
                }
            }
        }
    }
}

mod execute_draft_branch_burndown {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn covers_changed_unchanged_and_error_paths(has_changes in any::<bool>()) {
            let dir = fresh_prop_dir("rti-draft-bd");
            let clock = ManualClock::new();
            let Some(nz) = NonZeroU32::new(52) else {
                prop_assert!(false);
                return Ok(());
            };
            let temp_id = ManualTempIdPort::new(dir.clone(), nz);
            if let (Ok(programs), Ok(fix_commit), Ok(candidate), Ok(repo_path), Ok(rid), Ok(target_dir)) = (
                BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                GitOid::try_new(FIX_OID),
                CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                RuleId::try_new("rule:unwrap".to_owned()),
                parse_backtest_working_dir(dir.to_string_lossy().into_owned()),
            ) {
                let opts = BablFBacktestOptions {
                    fix_commit,
                    candidate,
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    rule_id: Some(rid.clone()),
                    repo_path,
                    scratch_dir: None,
                    signal_log: None,
                    timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                    stratum: WorkStratum::L2,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    burndown_mode: BurndownMode::DraftBranch,
                    plan_file: None,
                    draft_branch: DraftBranchName::try_new("draft/p".to_owned()).ok(),
                    autofix_tool: None,
                    format: OutputFormat::Json,
                };
                let huge = PathBuf::from("a".repeat(4080));
                let mut r_idle = PropRunner::new(Vec::new());
                let mut cleaned = 0u32;
                prop_assert!(
                    execute_draft_branch_burndown(
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        &programs,
                        &opts,
                        &rid,
                        &dir,
                        &target_dir,
                        "main",
                        &mut cleaned,
                    )
                    .is_err()
                );
                prop_assert_eq!(cleaned, 0);
                prop_assert!(
                    execute_draft_branch_burndown(
                        &mut r_idle,
                        &clock,
                        &temp_id,
                        &programs,
                        &opts,
                        &rid,
                        &huge,
                        &target_dir,
                        "draft/p",
                        &mut cleaned,
                    )
                    .is_err()
                );
                prop_assert_eq!(cleaned, 0);

                let porcelain = if has_changes { " M  b/a.rs\0" } else { "" };
                let mut steps = vec![
                    PropRunner::fail(1, "", ""),
                    PropRunner::ok(""),
                    PropRunner::env(0, "fixed", ""),
                    PropRunner::ok(porcelain),
                ];
                if has_changes {
                    steps.push(PropRunner::ok(""));
                    steps.push(PropRunner::ok(""));
                    steps.push(PropRunner::ok(FIX_OID));
                    steps.push(PropRunner::ok(""));
                }
                steps.push(PropRunner::ok(""));
                steps.push(PropRunner::ok(""));
                let mut r_ok = PropRunner::new(steps);
                let mut cnt = 0u32;
                let res = execute_draft_branch_burndown(
                    &mut r_ok,
                    &clock,
                    &temp_id,
                    &programs,
                    &opts,
                    &rid,
                    &dir,
                    &target_dir,
                    "draft/p",
                    &mut cnt,
                );
                prop_assert!(res.is_ok());
                prop_assert_eq!(cnt, 1);
                if let Ok(rep) = res {
                    prop_assert_eq!(rep.mode, BurndownMode::DraftBranch);
                    prop_assert_eq!(rep.gate_status, BurndownGateStatus::Permitted);
                    prop_assert_eq!(rep.candidate_check, None);
                    prop_assert_eq!(rep.autofix_tool, Some(AutofixToolKind::ClippyFix));
                    prop_assert_eq!(rep.draft_branch.as_deref(), has_changes.then_some("draft/p"));
                    prop_assert_eq!(rep.changed_files.is_empty(), !has_changes);
                }
                let status_args = r_ok
                    .recorded
                    .iter()
                    .find(|spec| {
                        spec.program.as_str() == "git"
                            && spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str) == Some("status")
                    })
                    .map(|spec| {
                        spec.args.as_slice()[2..].iter().map(|a| a.as_str().to_owned()).collect()
                    });
                prop_assert_eq!(
                    status_args,
                    Some(vec![
                        "status".to_owned(),
                        "--porcelain".to_owned(),
                        "-z".to_owned(),
                        "--untracked-files=all".to_owned(),
                    ])
                );

                for pre_err_steps in [
                    vec![PropStep::Run(Err(ProcessError::IoFailed("git io".to_owned())))],
                    vec![PropRunner::ok("")],
                    vec![PropRunner::fail(128, "", "show-ref")],
                    vec![PropStep::Run(Ok(ProcessOutput::new(ProcessExit::Signaled, "", "")))],
                ] {
                    let mut r_pre = PropRunner::new(pre_err_steps);
                    let mut c = 0u32;
                    prop_assert!(
                        execute_draft_branch_burndown(
                            &mut r_pre,
                            &clock,
                            &temp_id,
                            &programs,
                            &opts,
                            &rid,
                            &dir,
                            &target_dir,
                            "draft/e",
                            &mut c,
                        )
                        .is_err()
                    );
                    prop_assert_eq!(c, 0);
                }

                for err_steps in [
                    vec![PropRunner::fail(1, "", ""), PropRunner::fail(128, "", "wt")],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed(
                            "io".to_owned(),
                        )))),
                    ],
                    vec![PropRunner::fail(1, "", ""), PropRunner::ok(""), PropRunner::env(1, "", "fix")],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::fail(1, "", "st"),
                    ],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(" M a.rs\0"),
                        PropRunner::fail(1, "", "add"),
                    ],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(" M a.rs\0"),
                        PropRunner::ok(""),
                        PropRunner::fail(1, "", "cm"),
                    ],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(" M a.rs\0"),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::fail(128, "", "rev"),
                    ],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(" M a.rs\0"),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok("bad-oid\n"),
                    ],
                    vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(" M a.rs\0"),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(FIX_OID),
                        PropRunner::fail(128, "", "br"),
                    ],
                ] {
                    let mut r_err = PropRunner::new(err_steps);
                    let mut c = 0u32;
                    prop_assert!(
                        execute_draft_branch_burndown(
                            &mut r_err,
                            &clock,
                            &temp_id,
                            &programs,
                            &opts,
                            &rid,
                            &dir,
                            &target_dir,
                            "draft/e",
                            &mut c,
                        )
                        .is_err()
                    );
                    prop_assert_eq!(c, 1);
                }

                // File-as-scratch-dir and colliding pre-existing worktree dir fail closed without removal.
                let file_sc = dir.join("scratch-file");
                if fs::write(&file_sc, "x").is_ok() {
                    let mut r_fs = PropRunner::new(vec![PropRunner::fail(1, "", "")]);
                    let mut c_fs = 0u32;
                    prop_assert!(
                        execute_draft_branch_burndown(
                            &mut r_fs,
                            &clock,
                            &temp_id,
                            &programs,
                            &opts,
                            &rid,
                            &file_sc,
                            &target_dir,
                            "draft/e",
                            &mut c_fs,
                        )
                        .is_err()
                    );
                    prop_assert_eq!(c_fs, 0);
                }
                if let Some(nz88) = NonZeroU32::new(88) {
                    let col_temp = ManualTempIdPort::new(dir.clone(), nz88);
                    let short_oid = &FIX_OID[..12];
                    let col_wt =
                        dir.join(format!("{BACKTEST_WORKTREE_PREFIX}draft-{short_oid}-88-1"));
                    if fs::create_dir_all(&col_wt).is_ok() {
                        let sentinel = col_wt.join("keep");
                        drop(fs::write(&sentinel, "owner"));
                        let mut r_col = PropRunner::new(vec![PropRunner::fail(1, "", "")]);
                        let mut c_col = 0u32;
                        prop_assert!(
                            execute_draft_branch_burndown(
                                &mut r_col,
                                &clock,
                                &col_temp,
                                &programs,
                                &opts,
                                &rid,
                                &dir,
                                &target_dir,
                                "draft/e",
                                &mut c_col,
                            )
                            .is_err()
                        );
                        prop_assert_eq!(c_col, 0);
                        prop_assert!(sentinel.exists());
                    }
                    let eval_temp = ManualTempIdPort::new(dir.clone(), nz88);
                    let eval_wt =
                        dir.join(format!("{BACKTEST_WORKTREE_PREFIX}pre-{short_oid}-88-1"));
                    if fs::create_dir_all(&eval_wt).is_ok()
                        && let Ok(fix_oid) = GitOid::try_new(FIX_OID)
                    {
                        let sentinel = eval_wt.join("keep");
                        drop(fs::write(&sentinel, "owner"));
                        let mut r_ev = PropRunner::new(Vec::new());
                        let mut c_ev = 0u32;
                        prop_assert!(
                            evaluate_commit_in_detached_worktree(
                                &mut r_ev,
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
                                &mut c_ev,
                            )
                            .is_err()
                        );
                        prop_assert_eq!(c_ev, 0);
                        prop_assert!(sentinel.exists());
                    }
                }

                // Malformed porcelain status must fail closed without staging, committing, or branching.
                for malformed in [" M a.rs\n", "R  a.rs\0", "MU bad.rs\0"] {
                    let mut r_mal = PropRunner::new(vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(malformed),
                    ]);
                    let mut c = 0u32;
                    prop_assert!(
                        execute_draft_branch_burndown(
                            &mut r_mal,
                            &clock,
                            &temp_id,
                            &programs,
                            &opts,
                            &rid,
                            &dir,
                            &target_dir,
                            "draft/e",
                            &mut c,
                        )
                        .is_err()
                    );
                    prop_assert_eq!(c, 1);
                    let had_mutation_cmd = r_mal.recorded.iter().any(|spec| {
                        spec.program.as_str() == "git"
                            && matches!(
                                spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str),
                                Some("add" | "commit" | "checkout" | "branch")
                            )
                    });
                    prop_assert!(!had_mutation_cmd);
                }

                // Cover AstGrepRule YAML with fix, missing file, no-fix YAML, inline pattern, and
                // incompatible detector/tool pairs directly on execute_draft_branch_burndown.
                drop(fs::write(
                    dir.join("fix.yml"),
                    "id: r\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n",
                ));
                drop(fs::write(
                    dir.join("nofix.yml"),
                    "id: r\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\n",
                ));
                if let Ok(fix_cand) = CandidateSpec::try_new("fix.yml".to_owned()) {
                    let mut ag_opts = opts.clone();
                    ag_opts.detector_kind = CandidateDetectorKind::AstGrepRule;
                    ag_opts.candidate = fix_cand;
                    let mut ag_runner = PropRunner::new(vec![
                        PropRunner::fail(1, "", ""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "Applied 1 changes\n", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                    ]);
                    let mut ag_c = 0u32;
                    let ag_res = execute_draft_branch_burndown(
                        &mut ag_runner,
                        &clock,
                        &temp_id,
                        &programs,
                        &ag_opts,
                        &rid,
                        &dir,
                        &target_dir,
                        "draft/ag",
                        &mut ag_c,
                    );
                    prop_assert!(ag_res.is_ok());
                    prop_assert_eq!(ag_c, 1);

                    // Oversized scratch_dir fails staging before git runs.
                    let huge = PathBuf::from("a".repeat(4080));
                    let mut huge_idle = PropRunner::new(Vec::new());
                    let mut huge_c = 0u32;
                    prop_assert!(
                        execute_draft_branch_burndown(
                            &mut huge_idle,
                            &clock,
                            &temp_id,
                            &programs,
                            &ag_opts,
                            &rid,
                            &huge,
                            &target_dir,
                            "draft/ag-huge",
                            &mut huge_c,
                        )
                        .is_err()
                    );
                    prop_assert_eq!(huge_c, 0);
                }
                for (kind, spec, tool) in [
                    (CandidateDetectorKind::AstGrepRule, "missing.yml", None),
                    (CandidateDetectorKind::AstGrepRule, "nofix.yml", None),
                    (CandidateDetectorKind::AstGrepRule, "$X.unwrap()", None),
                    (CandidateDetectorKind::GeneratorImprovement, "some_test", None),
                    (
                        CandidateDetectorKind::ClippyConfig,
                        "clippy::unwrap_used",
                        Some(AutofixToolKind::AstGrepRewrite),
                    ),
                ] {
                    if let Ok(cand) = CandidateSpec::try_new(spec.to_owned()) {
                        let mut bad = opts.clone();
                        bad.detector_kind = kind;
                        bad.candidate = cand;
                        bad.autofix_tool = tool;
                        let mut idle = PropRunner::new(Vec::new());
                        let mut c = 0u32;
                        prop_assert!(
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
                        prop_assert_eq!(c, 0);
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod classify_detector_outcome {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn matches_verified_outcome_laws_for_all_exits_and_flags(
            exit_kind in 0u8..=2u8,
            nonzero_code in 1u8..=255u8,
            confirmed_clean in any::<bool>(),
            finding_exit_allowed in any::<bool>(),
            finding_count in prop::option::of(1u32..=100u32),
        ) {
            let exit = match exit_kind {
                0 => ProcessExit::Signaled,
                1 => ProcessExit::SUCCESS,
                _ => ProcessExit::Exited(ExitCode::new(nonzero_code)),
            };
            let findings = finding_count.and_then(NonZeroU32::new);
            let out = classify_detector_outcome(exit, confirmed_clean, finding_exit_allowed, findings);
            match exit {
                ProcessExit::Signaled => prop_assert_eq!(out, DetectorRunOutcome::DidNotRun),
                ProcessExit::Exited(code) if code.as_u8() == 0 => {
                    let expected = if confirmed_clean {
                        DetectorRunOutcome::Clean
                    } else {
                        DetectorRunOutcome::DidNotRun
                    };
                    prop_assert_eq!(out, expected);
                }
                ProcessExit::Exited(_) => {
                    let expected = match (finding_exit_allowed, findings) {
                        (true, Some(n)) => DetectorRunOutcome::Findings(n),
                        _ => DetectorRunOutcome::DidNotRun,
                    };
                    prop_assert_eq!(out, expected);
                }
            }
        }
    }
}

mod decide_backtest_evaluation {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn fails_closed_on_did_not_run_and_matches_verdict_otherwise(
            pre_tag in 0u8..=2u8,
            post_tag in 0u8..=2u8,
            pre_n in 1u32..=50u32,
            post_n in 1u32..=50u32,
        ) {
            let pre = match pre_tag {
                0 => DetectorRunOutcome::Clean,
                1 => DetectorRunOutcome::Findings(NonZeroU32::new(pre_n).unwrap_or(NonZeroU32::MIN)),
                _ => DetectorRunOutcome::DidNotRun,
            };
            let post = match post_tag {
                0 => DetectorRunOutcome::Clean,
                1 => DetectorRunOutcome::Findings(NonZeroU32::new(post_n).unwrap_or(NonZeroU32::MIN)),
                _ => DetectorRunOutcome::DidNotRun,
            };
            let decided = decide_backtest_evaluation(pre, post);
            match (pre, post) {
                (DetectorRunOutcome::DidNotRun, _) | (_, DetectorRunOutcome::DidNotRun) => {
                    prop_assert_eq!(decided, None);
                }
                (DetectorRunOutcome::Clean, DetectorRunOutcome::Clean) => {
                    prop_assert_eq!(
                        decided,
                        Some(BacktestEvaluation {
                            pre_fix_caught: false,
                            post_fix_false_positives: 0,
                            verdict: BacktestVerdict::MissedPreFix,
                        })
                    );
                }
                (DetectorRunOutcome::Clean, DetectorRunOutcome::Findings(fp)) => {
                    prop_assert_eq!(
                        decided,
                        Some(BacktestEvaluation {
                            pre_fix_caught: false,
                            post_fix_false_positives: fp.get(),
                            verdict: BacktestVerdict::MissedPreFix,
                        })
                    );
                }
                (DetectorRunOutcome::Findings(_), DetectorRunOutcome::Clean) => {
                    prop_assert_eq!(
                        decided,
                        Some(BacktestEvaluation {
                            pre_fix_caught: true,
                            post_fix_false_positives: 0,
                            verdict: BacktestVerdict::CleanCatch,
                        })
                    );
                }
                (DetectorRunOutcome::Findings(_), DetectorRunOutcome::Findings(fp)) => {
                    prop_assert_eq!(
                        decided,
                        Some(BacktestEvaluation {
                            pre_fix_caught: true,
                            post_fix_false_positives: fp.get(),
                            verdict: BacktestVerdict::PostFixFalsePositive,
                        })
                    );
                }
            }
        }
    }
}

mod build_ast_grep_inline_pattern_rule {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn encodes_arbitrary_printable_patterns_as_single_error_rust_rule(
            raw in "[ -~]{1,96}",
        ) {
            if let Ok(spec) = CandidateSpec::try_new(raw) {
                let encoded = build_ast_grep_inline_pattern_rule(&spec);
                let starts_brace = encoded.starts_with('{');
                let ends_brace = encoded.ends_with('}');
                prop_assert!(starts_brace);
                prop_assert!(ends_brace);
                prop_assert!(!encoded.contains('\n'));
                prop_assert!(!encoded.contains('\r'));

                let parsed = serde_json::from_str::<serde_json::Value>(&encoded);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    let obj = val.as_object();
                    prop_assert!(obj.is_some());
                    if let Some(map) = obj {
                        prop_assert_eq!(map.len(), 4);
                        prop_assert_eq!(
                            map.get("id").and_then(serde_json::Value::as_str),
                            Some(BACKTEST_INLINE_PATTERN_RULE_ID)
                        );
                        prop_assert_eq!(
                            map.get("language").and_then(serde_json::Value::as_str),
                            Some("Rust")
                        );
                        prop_assert_eq!(
                            map.get("severity").and_then(serde_json::Value::as_str),
                            Some("error")
                        );
                        let rule = map.get("rule").and_then(serde_json::Value::as_object);
                        prop_assert!(rule.is_some());
                        if let Some(rmap) = rule {
                            prop_assert_eq!(rmap.len(), 1);
                            prop_assert_eq!(
                                rmap.get("pattern").and_then(serde_json::Value::as_str),
                                Some(spec.as_str())
                            );
                        }
                    }
                }

                let yaml_docs = yaml_rust2::YamlLoader::load_from_str(&encoded);
                prop_assert!(yaml_docs.is_ok());
                if let Ok(docs) = yaml_docs {
                    prop_assert_eq!(docs.len(), 1);
                    prop_assert_eq!(docs[0]["id"].as_str(), Some(BACKTEST_INLINE_PATTERN_RULE_ID));
                    prop_assert_eq!(docs[0]["language"].as_str(), Some("Rust"));
                    prop_assert_eq!(docs[0]["severity"].as_str(), Some("error"));
                    prop_assert_eq!(docs[0]["rule"]["pattern"].as_str(), Some(spec.as_str()));
                }
            }
        }
    }
}

mod detector_command_spec {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn builds_expected_structured_command_specs_for_all_detector_kinds(
            use_yaml_ext in any::<bool>(),
            pat_suffix in "[a-z0-9_:\"'\\-#\\{\\}\\[\\]]{1,24}",
        ) {
            let dir = fresh_prop_dir("rti-det-cmd");
            let rule_name = if use_yaml_ext { "r.yaml" } else { "r.yml" };
            let pat_raw = format!("$X.unwrap({pat_suffix})");
            if let (Ok(programs), Ok(wd), Ok(lint), Ok(rule), Ok(pat), Ok(ver), Ok(chk)) = (
                BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                parse_backtest_working_dir(dir.to_string_lossy().into_owned()),
                CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                CandidateSpec::try_new(rule_name.to_owned()),
                CandidateSpec::try_new(pat_raw),
                CandidateSpec::try_new("verify".to_owned()),
                CandidateSpec::try_new("glossary".to_owned()),
            ) {
                let clippy = detector_command_spec(CandidateDetectorKind::ClippyConfig, &lint, wd.clone(), &programs);
                prop_assert_eq!(clippy.program.as_str(), "cargo");
                prop_assert_eq!(
                    clippy.args.as_slice(),
                    ["clippy", "--workspace", "--all-targets", "--message-format=json", "--", "-D", "clippy::unwrap_used"]
                );

                let scan = detector_command_spec(CandidateDetectorKind::AstGrepRule, &rule, wd.clone(), &programs);
                prop_assert_eq!(scan.program.as_str(), "ast-grep");
                prop_assert_eq!(
                    scan.args.as_slice(),
                    ["scan", "--rule", rule_name, "--error", "--json=stream", "."]
                );

                let scan_pat = detector_command_spec(CandidateDetectorKind::AstGrepRule, &pat, wd.clone(), &programs);
                let expected_inline = build_ast_grep_inline_pattern_rule(&pat);
                prop_assert_eq!(scan_pat.program.as_str(), "ast-grep");
                prop_assert_eq!(
                    scan_pat.args.as_slice(),
                    ["scan", "--inline-rules", expected_inline.as_str(), "--error", "--json=stream", "."]
                );

                let v_all = detector_command_spec(CandidateDetectorKind::XtaskVerifyCheck, &ver, wd.clone(), &programs);
                prop_assert_eq!(v_all.args.as_slice(), ["xtask", "verify"]);

                let v_chk = detector_command_spec(CandidateDetectorKind::XtaskVerifyCheck, &chk, wd.clone(), &programs);
                prop_assert_eq!(v_chk.args.as_slice(), ["xtask", "verify", "--check", "glossary"]);

                let gen_c = detector_command_spec(CandidateDetectorKind::GeneratorImprovement, &chk, wd, &programs);
                prop_assert_eq!(gen_c.args.as_slice(), ["test", "--workspace", "glossary"]);
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod classify_detector_run {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn classifies_all_detector_kinds_and_never_accepts_signaled_or_broken_runs(
            count in 1u32..=5u32,
        ) {
            let ex0 = ProcessExit::SUCCESS;
            let ex1 = ProcessExit::Exited(ExitCode::new(1));
            let ex6 = ProcessExit::Exited(ExitCode::new(6));
            let ex101 = ProcessExit::Exited(ExitCode::new(101));

            if let (Ok(lint), Ok(group), Ok(rule), Ok(ver), Ok(chk), Ok(test_c)) = (
                CandidateSpec::try_new("clippy::unwrap-used".to_owned()),
                CandidateSpec::try_new("clippy::pedantic".to_owned()),
                CandidateSpec::try_new("rule.yml".to_owned()),
                CandidateSpec::try_new("verify".to_owned()),
                CandidateSpec::try_new("glossary".to_owned()),
                CandidateSpec::try_new("babl_20".to_owned()),
            ) {
                // Signal is always DidNotRun for every detector kind.
                for (kind, spec) in [
                    (CandidateDetectorKind::ClippyConfig, &lint),
                    (CandidateDetectorKind::AstGrepRule, &rule),
                    (CandidateDetectorKind::XtaskVerifyCheck, &chk),
                    (CandidateDetectorKind::GeneratorImprovement, &test_c),
                ] {
                    prop_assert_eq!(
                        classify_detector_run(kind, spec, &ProcessOutput::new(ProcessExit::Signaled, "", "sig")),
                        ClassifiedDetectorRun { outcome: DetectorRunOutcome::DidNotRun, witness: None }
                    );
                }

                // ClippyConfig
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::ClippyConfig, &lint, &ProcessOutput::new(ex0, "", "")).outcome,
                    DetectorRunOutcome::Clean
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::ClippyConfig, &lint, &ProcessOutput::new(ex1, "", "bad")).outcome,
                    DetectorRunOutcome::DidNotRun
                );
                let non_match = "not json\n{\"reason\":\"build-finished\"}\n{\"reason\":\"compiler-message\"}\n{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"code\":{\"code\":\"clippy::unwrap_used\"}}}\n{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"code\":{\"code\":\"E0308\"},\"children\":[{\"level\":\"note\",\"message\":\"unrelated note\"},{\"level\":\"note\",\"message\":\"requested on the command line with `-D clippy::other`\"}]}}\n";
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::ClippyConfig, &lint, &ProcessOutput::new(ex101, non_match, "err")).outcome,
                    DetectorRunOutcome::DidNotRun
                );
                let mut clippy_lines = String::new();
                for _ in 0..count {
                    clippy_lines.push_str(
                        "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"message\":\"used unwrap\",\"code\":{\"code\":\"clippy::unwrap_used\"},\"rendered\":\"src/lib.rs:1: error: clippy::unwrap_used\\n\"}}\n",
                    );
                }
                let clippy_res = classify_detector_run(
                    CandidateDetectorKind::ClippyConfig,
                    &lint,
                    &ProcessOutput::new(ex101, &clippy_lines, ""),
                );
                prop_assert_eq!(clippy_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN)));
                prop_assert_eq!(clippy_res.witness.as_deref(), Some("src/lib.rs:1: error: clippy::unwrap_used"));

                let group_line = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"message\":\"doc\",\"code\":{\"code\":\"clippy::doc_markdown\"},\"children\":[{\"level\":\"note\",\"message\":\"requested on the command line with `-D clippy::pedantic`\"}]}}\n";
                let g_res = classify_detector_run(CandidateDetectorKind::ClippyConfig, &group, &ProcessOutput::new(ex101, group_line, ""));
                prop_assert_eq!(g_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
                prop_assert_eq!(g_res.witness.as_deref(), Some("doc"));

                let blank_line = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"message\":\"\",\"rendered\":\" \",\"code\":{\"code\":\"clippy::unwrap_used\"}}}\n";
                prop_assert!(
                    classify_detector_run(CandidateDetectorKind::ClippyConfig, &lint, &ProcessOutput::new(ex101, blank_line, ""))
                        .witness
                        .is_some()
                );

                // AstGrepRule
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex0, "", "")).outcome,
                    DetectorRunOutcome::Clean
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex6, "", "err")).outcome,
                    DetectorRunOutcome::DidNotRun
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, "[]", "")).outcome,
                    DetectorRunOutcome::DidNotRun
                );
                let arr = "[{\"file\":\"a.rs\",\"range\":{\"start\":{\"line\":0}},\"message\":\"m\"},{\"file\":\"b.rs\",\"ruleId\":\"r\"},1]";
                let arr_res = classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, arr, ""));
                prop_assert_eq!(arr_res.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(2).unwrap_or(NonZeroU32::MIN)));
                prop_assert_eq!(arr_res.witness.as_deref(), Some("a.rs:1: m"));

                for line in [
                    "{\"file\":\"a.rs\",\"ruleId\":\"r1\"}\nnot-json\n123\n",
                    "{\"text\":\"x.unwrap()\"}\n",
                    "{\"file\":\"only.rs\"}\n",
                    "{}\n",
                ] {
                    let r = classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, line, ""));
                    prop_assert_eq!(r.outcome, DetectorRunOutcome::Findings(NonZeroU32::MIN));
                    prop_assert!(r.witness.is_some());
                }
                let mut stream = String::new();
                for _ in 0..count {
                    stream.push_str("{\"file\":\"a.rs\",\"text\":\"u\"}\n");
                }
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, &stream, "")).outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN))
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, "", format!("Error: {count} error(s) found in code.\n"))).outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN))
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, format!("Error: {count} error(s) found in code.\n"), "")).outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN))
                );
                prop_assert_eq!(
                    classify_detector_run(
                        CandidateDetectorKind::AstGrepRule,
                        &rule,
                        &ProcessOutput::new(
                            ex1,
                            "[not-json\n",
                            "info: scan\nError: unrelated\nError: abc error(s) found in code.\nError: 0 error(s) found in code.\n",
                        ),
                    )
                    .outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::MIN)
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::AstGrepRule, &rule, &ProcessOutput::new(ex1, "", "")).outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::MIN)
                );

                // XtaskVerifyCheck
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &ver, &ProcessOutput::new(ex0, "verify: passed\n", "")).outcome,
                    DetectorRunOutcome::Clean
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &ver, &ProcessOutput::new(ex0, "ok\n", "")).outcome,
                    DetectorRunOutcome::DidNotRun
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &chk, &ProcessOutput::new(ex0, "verify: passed glossary\n", "")).outcome,
                    DetectorRunOutcome::Clean
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &chk, &ProcessOutput::new(ex0, "verify: passed other\n", "")).outcome,
                    DetectorRunOutcome::DidNotRun
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &ver, &ProcessOutput::new(ex1, "", "xtask `verify` failed: bad\n")).outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::MIN)
                );
                prop_assert_eq!(
                    classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &chk, &ProcessOutput::new(ex1, "xtask `verify` failed: glossary mismatch\n", "")).outcome,
                    DetectorRunOutcome::Findings(NonZeroU32::MIN)
                );
                for bad_v in [
                    ProcessOutput::new(ex1, "", "xtask `verify` failed: other\n"),
                    ProcessOutput::new(ex1, "", "xtask `verify` failed: unknown verify check glossary\n"),
                    ProcessOutput::new(ex1, "xtask `verify` failed: usage: glossary\n", ""),
                    ProcessOutput::new(ex1, "", "other error\n"),
                    ProcessOutput::new(ex101, "", "compile error\n"),
                ] {
                    prop_assert_eq!(
                        classify_detector_run(CandidateDetectorKind::XtaskVerifyCheck, &chk, &bad_v).outcome,
                        DetectorRunOutcome::DidNotRun
                    );
                }

                // GeneratorImprovement
                prop_assert_eq!(
                    classify_detector_run(
                        CandidateDetectorKind::GeneratorImprovement,
                        &test_c,
                        &ProcessOutput::new(ex0, format!("test result: ok. {count} passed; 0 failed;\n"), ""),
                    ).outcome,
                    DetectorRunOutcome::Clean
                );
                for bad_g in [
                    ProcessOutput::new(ex0, "test result: ok. 0 passed; 0 failed;\n", ""),
                    ProcessOutput::new(ex0, "test result: bad\ntest result: ok. x passed; y failed;\n", ""),
                    ProcessOutput::new(ex0, "test result: ok. 1 passed; 1 failed;\n", ""),
                    ProcessOutput::new(ex101, "", "compile err\n"),
                    ProcessOutput::new(ex101, "test result: ok. 1 passed; 0 failed;\n", ""),
                    ProcessOutput::new(ex1, "test result: FAILED. 0 passed; 1 failed;\n", ""),
                ] {
                    prop_assert_eq!(
                        classify_detector_run(CandidateDetectorKind::GeneratorImprovement, &test_c, &bad_g).outcome,
                        DetectorRunOutcome::DidNotRun
                    );
                }
                let gf1 = classify_detector_run(
                    CandidateDetectorKind::GeneratorImprovement,
                    &test_c,
                    &ProcessOutput::new(
                        ex101,
                        format!(
                            "running 2 tests\ntest other ... ok\ntest babl_20 ... FAILED\ntest result: FAILED. 1 passed; {count} failed;\n"
                        ),
                        "",
                    ),
                );
                prop_assert_eq!(gf1.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN)));
                prop_assert_eq!(gf1.witness.as_deref(), Some("test babl_20 ... FAILED"));
                let gf2 = classify_detector_run(
                    CandidateDetectorKind::GeneratorImprovement,
                    &test_c,
                    &ProcessOutput::new(ex101, format!("test result: FAILED. 0 passed; {count} failed;\n"), ""),
                );
                prop_assert_eq!(gf2.outcome, DetectorRunOutcome::Findings(NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN)));
                let expected_gf2 = format!("test result: FAILED. 0 passed; {count} failed;");
                prop_assert_eq!(gf2.witness.as_deref(), Some(expected_gf2.as_str()));
            }
        }
    }
}

mod queue_plan_task_disposition {
    use super::*;

    mod is_success {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn agrees_with_success_variants(idx in 0usize..3) {
                let members = [
                    QueuePlanTaskDisposition::QueuedNew,
                    QueuePlanTaskDisposition::ReusedExisting,
                    QueuePlanTaskDisposition::Failed,
                ];
                let disp = members[idx];
                prop_assert_eq!(
                    disp.is_success(),
                    matches!(
                        disp,
                        QueuePlanTaskDisposition::QueuedNew
                            | QueuePlanTaskDisposition::ReusedExisting
                    )
                );
            }
        }
    }
}

mod classify_queue_plan_task_outcome {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn satisfies_verus_decision_contract(
            add_ok in any::<bool>(),
            dup in any::<bool>(),
            matched in any::<bool>(),
        ) {
            let out = classify_queue_plan_task_outcome(add_ok, dup, matched);
            if add_ok {
                prop_assert_eq!(out, QueuePlanTaskDisposition::QueuedNew);
            } else if dup && matched {
                prop_assert_eq!(out, QueuePlanTaskDisposition::ReusedExisting);
            } else {
                prop_assert_eq!(out, QueuePlanTaskDisposition::Failed);
            }
            prop_assert_eq!(out.is_success(), add_ok || (dup && matched));
        }
    }
}

mod resolve_backtest_plan_file {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn resolves_default_under_repo_preserves_explicit_and_rejects_overflow(
            repo_seg in "[a-z0-9_-]{1,16}",
            explicit_seg in "[a-z0-9_-]{1,16}",
            use_explicit in any::<bool>(),
        ) {
            let repo_raw = format!("/tmp/{repo_seg}");
            if let Ok(repo) = WatchRepoPath::try_new(repo_raw.clone()) {
                if use_explicit {
                    if let Ok(explicit) = PlanPath::try_new(format!("{explicit_seg}/plan.yaml")) {
                        let resolved = resolve_backtest_plan_file(&repo, Some(&explicit));
                        prop_assert_eq!(resolved.ok(), Some(explicit));
                    }
                } else {
                    let resolved = resolve_backtest_plan_file(&repo, None);
                    prop_assert_eq!(
                        resolved.ok().map(|p| p.as_str().to_owned()),
                        Some(format!("{repo_raw}/{DEFAULT_BACKTEST_PLAN_FILE}"))
                    );
                }
            }
            if let Ok(huge) = WatchRepoPath::try_new("r".repeat(4092)) {
                prop_assert!(resolve_backtest_plan_file(&huge, None).is_err());
            }
        }
    }
}

mod format_burndown_task_title {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn prefixes_rule_id_deterministically(seg in "[a-z0-9_-]{1,20}") {
            if let Ok(rule) = RuleId::try_new(format!("rule:{seg}")) {
                prop_assert_eq!(
                    format_burndown_task_title(&rule),
                    format!("Burn down ratified rule rule:{seg}")
                );
            }
        }
    }
}

mod format_burndown_task_description {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn embeds_kind_candidate_and_fix_oid(
            kind_idx in 0usize..4,
            cand_seg in "[a-z0-9_:-]{1,20}",
            use_sha256 in any::<bool>(),
        ) {
            let kind = CandidateDetectorKind::members()[kind_idx];
            let oid_raw = if use_sha256 { "a".repeat(64) } else { FIX_OID.to_owned() };
            if let (Ok(cand), Ok(oid)) = (CandidateSpec::try_new(cand_seg), GitOid::try_new(oid_raw)) {
                let desc = format_burndown_task_description(kind, &cand, &oid);
                prop_assert_eq!(
                    desc,
                    format!(
                        "Apply ratified {} candidate `{}` from fix commit {}",
                        kind.as_str(),
                        cand.as_str(),
                        oid.as_str()
                    )
                );
            }
        }
    }
}

mod dag_chart_add_command_spec {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn places_file_before_add_and_id_last(
            plan_seg in "[a-z0-9_-]{1,12}",
            id_seg in "[A-Z0-9-]{1,12}",
        ) {
            if let (Ok(programs), Ok(plan)) = (
                BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                PlanPath::try_new(format!("/repo/{plan_seg}/plan.yaml")),
            ) {
                if let Ok(spec) = dag_chart_add_command_spec(
                    &programs,
                    &plan,
                    &id_seg,
                    "Burn down ratified rule r",
                    "Apply ratified clippy_config candidate `c` from fix commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ) {
                    prop_assert_eq!(spec.program.as_str(), "dag-chart");
                    prop_assert!(spec.working_dir.is_none());
                    prop_assert_eq!(
                        spec.args.as_slice(),
                        &[
                            "--file".to_owned(),
                            plan.as_str().to_owned(),
                            "add".to_owned(),
                            "--title".to_owned(),
                            "Burn down ratified rule r".to_owned(),
                            "--description".to_owned(),
                            "Apply ratified clippy_config candidate `c` from fix commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                            id_seg.clone(),
                        ]
                    );
                } else {
                    prop_assert!(false, "valid dag_chart_add_command_spec must succeed");
                }
                let bad = dag_chart_add_command_spec(
                    &programs,
                    &plan,
                    &id_seg,
                    "Title",
                    &format!("sekrit-{id_seg}\0desc"),
                );
                prop_assert!(bad.as_ref().is_err_and(|err| !err.to_string().contains("sekrit")));
            }
        }
    }
}

mod dag_chart_show_command_spec {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn places_file_before_show_and_id_last(
            plan_seg in "[a-z0-9_-]{1,12}",
            id_seg in "[A-Z0-9-]{1,12}",
        ) {
            if let (Ok(programs), Ok(plan)) = (
                BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                PlanPath::try_new(format!("/repo/{plan_seg}/plan.yaml")),
            ) {
                if let Ok(spec) = dag_chart_show_command_spec(&programs, &plan, &id_seg) {
                    prop_assert_eq!(spec.program.as_str(), "dag-chart");
                    prop_assert!(spec.working_dir.is_none());
                    prop_assert_eq!(
                        spec.args.as_slice(),
                        &[
                            "--file".to_owned(),
                            plan.as_str().to_owned(),
                            "show".to_owned(),
                            id_seg.clone(),
                        ]
                    );
                } else {
                    prop_assert!(false, "valid dag_chart_show_command_spec must succeed");
                }
                let bad = dag_chart_show_command_spec(&programs, &plan, &format!("sekrit-{id_seg}\0"));
                prop_assert!(bad.as_ref().is_err_and(|err| !err.to_string().contains("sekrit")));
            }
        }
    }
}

mod is_dag_chart_duplicate_task_stderr {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn detects_exact_duplicate_lines_and_rejects_suffixes(
            id_seg in "[A-Z0-9]{1,12}",
            with_error_prefix in any::<bool>(),
        ) {
            let task_id = format!("T-BURNDOWN-{id_seg}");
            let stderr = if with_error_prefix {
                format!("Error: task already exists: {task_id}\n")
            } else {
                format!("  task already exists: {task_id}  \n")
            };
            prop_assert!(is_dag_chart_duplicate_task_stderr(&stderr, &task_id));
            let extra_stderr = format!("Error: task already exists: {task_id}-EXTRA\n");
            prop_assert!(!is_dag_chart_duplicate_task_stderr(&extra_stderr, &task_id));
            prop_assert!(!is_dag_chart_duplicate_task_stderr("Error: unrecognized subcommand", &task_id));
        }
    }
}

mod existing_burndown_task_matches_json {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn matches_exact_rule_and_candidate_across_valid_oids_and_rejects_mismatches(
            kind_idx in 0usize..4,
            rule_seg in "[a-z0-9_-]{1,16}",
            cand_seg in "[a-z0-9_:` -]{1,20}",
            use_sha256 in any::<bool>(),
        ) {
            let kind = CandidateDetectorKind::members()[kind_idx];
            let other_kind = CandidateDetectorKind::members()[(kind_idx + 1) % 4];
            let oid_raw = if use_sha256 { "b".repeat(64) } else { PARENT_OID.to_owned() };
            let cand_trimmed = cand_seg.trim();
            if !cand_trimmed.is_empty()
                && let (Ok(rule), Ok(cand), Ok(other_cand), Ok(oid)) = (
                    RuleId::try_new(format!("rule:{rule_seg}")),
                    CandidateSpec::try_new(cand_trimmed.to_owned()),
                    CandidateSpec::try_new(format!("{cand_trimmed}-other")),
                    GitOid::try_new(oid_raw),
                )
            {
                let task_id = derive_burndown_task_id(&rule);
                let title = format_burndown_task_title(&rule);
                let desc = format_burndown_task_description(kind, &cand, &oid);
                let good_json = serde_json::json!({
                    "id": task_id,
                    "title": title,
                    "description": desc,
                    "status": "pending",
                })
                .to_string();
                prop_assert!(existing_burndown_task_matches_json(
                    &good_json, &task_id, &rule, kind, &cand
                ));

                // Mismatches fail closed
                let malformed_json = "{invalid";
                prop_assert!(!existing_burndown_task_matches_json(
                    malformed_json, &task_id, &rule, kind, &cand
                ));
                prop_assert!(!existing_burndown_task_matches_json(
                    &good_json, "T-WRONG", &rule, kind, &cand
                ));
                prop_assert!(!existing_burndown_task_matches_json(
                    &good_json, &task_id, &rule, other_kind, &cand
                ));
                prop_assert!(!existing_burndown_task_matches_json(
                    &good_json, &task_id, &rule, kind, &other_cand
                ));

                for bad_json in [
                    serde_json::json!({"id": task_id, "description": desc}).to_string(),
                    serde_json::json!({"id": task_id, "title": "other", "description": desc}).to_string(),
                    serde_json::json!({"id": task_id, "title": title}).to_string(),
                    serde_json::json!({"id": task_id, "title": title, "description": "no-sep"}).to_string(),
                    serde_json::json!({"id": task_id, "title": title, "description": format!("Apply ratified {} candidate `{}` from fix commit not-an-oid", kind.as_str(), cand.as_str())}).to_string(),
                    serde_json::json!({"id": task_id, "title": title, "description": format!("Apply ratified {} candidate `{}` from fix commit {}", kind.as_str(), cand.as_str(), oid.as_str().to_ascii_uppercase())}).to_string(),
                ] {
                    prop_assert!(!existing_burndown_task_matches_json(
                        &bad_json, &task_id, &rule, kind, &cand
                    ));
                }
            }
        }
    }
}

mod classify_draft_branch_ref_check {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn classifies_all_exits_matching_verus_spec(
            exit_kind in 0u8..=3u8,
            err_code in 2u8..=255u8,
        ) {
            let (exit, expected) = match exit_kind {
                0 => (ProcessExit::Signaled, DraftBranchRefAvailability::CheckFailed),
                1 => (ProcessExit::SUCCESS, DraftBranchRefAvailability::AlreadyExists),
                2 => (ProcessExit::Exited(ExitCode::new(1)), DraftBranchRefAvailability::Available),
                _ => (
                    ProcessExit::Exited(ExitCode::new(err_code)),
                    DraftBranchRefAvailability::CheckFailed,
                ),
            };
            prop_assert_eq!(classify_draft_branch_ref_check(exit), expected);
        }
    }
}

mod decide_draft_branch_commit {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn matches_has_changes_flag(has_changes in any::<bool>()) {
            let expected = if has_changes {
                DraftBranchCommitAction::CommitAndCreateBranch
            } else {
                DraftBranchCommitAction::SkipNoChanges
            };
            prop_assert_eq!(decide_draft_branch_commit(has_changes), expected);
        }
    }
}

mod default_autofix_tool_for {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn maps_closed_detector_kinds_to_fitting_default_or_none(kind_idx in 0usize..4) {
            let kinds = CandidateDetectorKind::members();
            for offset in 0..kinds.len() {
                let kind = kinds[(kind_idx + offset) % kinds.len()];
                let expected = match kind {
                    CandidateDetectorKind::ClippyConfig => Some(AutofixToolKind::ClippyFix),
                    CandidateDetectorKind::AstGrepRule => Some(AutofixToolKind::AstGrepRewrite),
                    CandidateDetectorKind::XtaskVerifyCheck
                    | CandidateDetectorKind::GeneratorImprovement => None,
                };
                prop_assert_eq!(default_autofix_tool_for(kind), expected);
            }
        }
    }
}

mod autofix_tool_fits_detector {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn accepts_only_clippy_with_clippy_fix_and_ast_grep_with_ast_grep_rewrite(
            kind_idx in 0usize..4,
            tool_idx in 0usize..2,
        ) {
            let kinds = CandidateDetectorKind::members();
            let tools = AutofixToolKind::members();
            for k_off in 0..kinds.len() {
                for t_off in 0..tools.len() {
                    let kind = kinds[(kind_idx + k_off) % kinds.len()];
                    let tool = tools[(tool_idx + t_off) % tools.len()];
                    let expected = default_autofix_tool_for(kind) == Some(tool);
                    prop_assert_eq!(autofix_tool_fits_detector(kind, tool), expected);
                }
            }
        }
    }
}

mod resolve_autofix_tool {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn resolves_default_and_explicit_tool_fail_closed(
            kind_idx in 0usize..4,
            tool_idx in 0usize..2,
        ) {
            let kinds = CandidateDetectorKind::members();
            let tools = AutofixToolKind::members();
            for k_off in 0..kinds.len() {
                let kind = kinds[(kind_idx + k_off) % kinds.len()];
                prop_assert_eq!(resolve_autofix_tool(kind, None), default_autofix_tool_for(kind));
                for t_off in 0..tools.len() {
                    let tool = tools[(tool_idx + t_off) % tools.len()];
                    let resolved = resolve_autofix_tool(kind, Some(tool));
                    if autofix_tool_fits_detector(kind, tool) {
                        prop_assert_eq!(resolved, Some(tool));
                    } else {
                        prop_assert_eq!(resolved, None);
                    }
                    if let Some(chosen) = resolved {
                        prop_assert!(autofix_tool_fits_detector(kind, chosen));
                    }
                }
            }
        }
    }
}

mod ast_grep_rule_yaml_has_fix {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn validates_string_and_template_fix_and_rejects_invalid_yaml_or_missing_fix(
            tmpl in "[a-zA-Z0-9_$.()]{0,16}",
        ) {
            let str_yaml = format!("id: r\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix: \"{tmpl}\"\n");
            let obj_yaml = format!(
                "id: r\nlanguage: rust\nrule:\n  pattern: $X.unwrap()\nfix:\n  template: \"{tmpl}\"\n"
            );
            prop_assert!(ast_grep_rule_yaml_has_fix(str_yaml.as_bytes()));
            prop_assert!(ast_grep_rule_yaml_has_fix(obj_yaml.as_bytes()));

            for bad in [
                &[0xffu8, 0xfeu8][..],
                b":\n  - [\n",
                b"",
                b"- list\n",
                b"id: no-fix\nlanguage: rust\n",
                b"id: null-fix\nfix: null\n",
                b"id: empty-hash\nfix: {}\n",
                b"id: bad-template\nfix:\n  template: 1\n",
            ] {
                prop_assert!(!ast_grep_rule_yaml_has_fix(bad));
            }
        }
    }
}

mod resolve_draft_autofix_tool {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn enforces_compatibility_and_yaml_fix_presence(
            kind_idx in 0usize..4,
            name_seg in "[a-z0-9_-]{1,10}",
        ) {
            let kinds = CandidateDetectorKind::members();
            let requests = [None, Some(AutofixToolKind::ClippyFix), Some(AutofixToolKind::AstGrepRewrite)];
            let yaml_spec = format!("{name_seg}.yml");
            let inline_spec = format!("${name_seg}.unwrap()");
            let fix_bytes: &[u8] = b"id: r\nfix: $X\n";
            let no_fix_bytes: &[u8] = b"id: r\nrule:\n  pattern: $X\n";

            if let (Ok(yaml_cand), Ok(inline_cand)) = (
                CandidateSpec::try_new(yaml_spec),
                CandidateSpec::try_new(inline_spec),
            ) {
                for k_off in 0..kinds.len() {
                    let kind = kinds[(kind_idx + k_off) % kinds.len()];
                    for &requested in &requests {
                        for (cand, is_yaml, bytes, has_fix) in [
                            (&yaml_cand, true, Some(fix_bytes), true),
                            (&yaml_cand, true, Some(no_fix_bytes), false),
                            (&yaml_cand, true, None, false),
                            (&inline_cand, false, None, false),
                        ] {
                            let res = resolve_draft_autofix_tool(kind, cand, requested, bytes);
                            let expected = resolve_autofix_tool(kind, requested).filter(|tool| {
                                *tool != AutofixToolKind::AstGrepRewrite || (is_yaml && has_fix)
                            });
                            match expected {
                                Some(tool) => prop_assert_eq!(res, Ok(tool)),
                                None => prop_assert!(res.is_err()),
                            }
                        }
                    }
                }
            }
        }
    }
}

mod autofix_command_spec {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn constructs_scoped_clippy_fix_and_ast_grep_scan_update_all(
            lint_seg in "[a-z0-9_]{1,12}",
            rule_seg in "[a-z0-9_-]{1,12}",
        ) {
            let dir = fresh_prop_dir("rti-autofix-cmd");
            if let (Ok(programs), Ok(wd), Ok(lint), Ok(rule)) = (
                BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                parse_backtest_working_dir(dir.to_string_lossy().into_owned()),
                CandidateSpec::try_new(format!("clippy::{lint_seg}")),
                CandidateSpec::try_new(format!("{rule_seg}.yml")),
            ) {
                let clippy =
                    autofix_command_spec(AutofixToolKind::ClippyFix, &lint, wd.clone(), &programs);
                prop_assert_eq!(clippy.program.as_str(), "cargo");
                prop_assert_eq!(clippy.working_dir.as_ref(), Some(&wd));
                prop_assert_eq!(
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
                        lint.as_str(),
                    ]
                );

                let ag = autofix_command_spec(
                    AutofixToolKind::AstGrepRewrite,
                    &rule,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(ag.program.as_str(), "ast-grep");
                prop_assert_eq!(ag.working_dir.as_ref(), Some(&wd));
                prop_assert_eq!(
                    ag.args.as_slice(),
                    ["scan", "--rule", rule.as_str(), "--update-all", "."]
                );
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod candidate_rule_file_requirement {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn classifies_all_detector_kinds_and_yaml_flags(
            kind_idx in 0usize..4usize,
            is_yaml in any::<bool>(),
        ) {
            let kind = CandidateDetectorKind::members()[kind_idx];
            let expected = if kind == CandidateDetectorKind::AstGrepRule && is_yaml {
                CandidateRuleFileRequirement::RequiredYamlRuleFile
            } else {
                CandidateRuleFileRequirement::InlineOrNonRuleFile
            };
            prop_assert_eq!(candidate_rule_file_requirement(kind, is_yaml), expected);
        }
    }
}

mod classify_rule_file_target {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn partitions_exists_and_regular_file_pairs(
            exists in any::<bool>(),
            is_regular in any::<bool>(),
        ) {
            let expected = if !exists {
                RuleFileTargetValidity::Missing
            } else if is_regular {
                RuleFileTargetValidity::RegularFile
            } else {
                RuleFileTargetValidity::NotRegularFile
            };
            prop_assert_eq!(classify_rule_file_target(exists, is_regular), expected);
        }
    }
}

mod decide_rule_file_resolution {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn maps_every_requirement_and_validity_total_and_fail_closed(
            req_yaml in any::<bool>(),
            validity_idx in 0usize..3usize,
        ) {
            let req = if req_yaml {
                CandidateRuleFileRequirement::RequiredYamlRuleFile
            } else {
                CandidateRuleFileRequirement::InlineOrNonRuleFile
            };
            let validity = [
                RuleFileTargetValidity::RegularFile,
                RuleFileTargetValidity::Missing,
                RuleFileTargetValidity::NotRegularFile,
            ][validity_idx];
            let expected = match (req, validity) {
                (
                    CandidateRuleFileRequirement::RequiredYamlRuleFile,
                    RuleFileTargetValidity::RegularFile,
                ) => RuleFileResolution::StageRequiredYamlFile,
                (
                    CandidateRuleFileRequirement::RequiredYamlRuleFile,
                    RuleFileTargetValidity::Missing,
                ) => RuleFileResolution::RejectMissing,
                (
                    CandidateRuleFileRequirement::RequiredYamlRuleFile,
                    RuleFileTargetValidity::NotRegularFile,
                ) => RuleFileResolution::RejectNotRegularFile,
                (
                    CandidateRuleFileRequirement::InlineOrNonRuleFile,
                    RuleFileTargetValidity::RegularFile,
                ) => RuleFileResolution::ReadOptionalFile,
                (
                    CandidateRuleFileRequirement::InlineOrNonRuleFile,
                    RuleFileTargetValidity::Missing | RuleFileTargetValidity::NotRegularFile,
                ) => RuleFileResolution::TreatAsInline,
            };
            prop_assert_eq!(decide_rule_file_resolution(req, validity), expected);
        }
    }
}

mod resolved_candidate_content {
    use super::*;

    mod as_bytes {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn returns_slice_for_file_variants_and_none_for_inline(
                bytes in proptest::collection::vec(any::<u8>(), 0..32),
            ) {
                let req = ResolvedCandidateContent::RequiredRuleFile(bytes.clone());
                let opt = ResolvedCandidateContent::OptionalFile(bytes.clone());
                prop_assert_eq!(req.as_bytes(), Some(bytes.as_slice()));
                prop_assert_eq!(opt.as_bytes(), Some(bytes.as_slice()));
                prop_assert_eq!(ResolvedCandidateContent::Inline.as_bytes(), None);
            }
        }
    }

    mod required_rule_bytes {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn returns_slice_strictly_for_required_rule_files(
                bytes in proptest::collection::vec(any::<u8>(), 0..32),
            ) {
                let req = ResolvedCandidateContent::RequiredRuleFile(bytes.clone());
                let opt = ResolvedCandidateContent::OptionalFile(bytes.clone());
                prop_assert_eq!(req.required_rule_bytes(), Some(bytes.as_slice()));
                prop_assert_eq!(opt.required_rule_bytes(), None);
                prop_assert_eq!(ResolvedCandidateContent::Inline.required_rule_bytes(), None);
            }
        }
    }

    mod into_bytes {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn returns_owned_vec_for_file_variants_and_none_for_inline(
                bytes in proptest::collection::vec(any::<u8>(), 0..32),
            ) {
                prop_assert_eq!(
                    ResolvedCandidateContent::RequiredRuleFile(bytes.clone()).into_bytes(),
                    Some(bytes.clone())
                );
                prop_assert_eq!(
                    ResolvedCandidateContent::OptionalFile(bytes.clone()).into_bytes(),
                    Some(bytes)
                );
                prop_assert_eq!(ResolvedCandidateContent::Inline.into_bytes(), None);
            }
        }
    }
}

mod resolve_candidate_content {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn classifies_required_optional_inline_missing_and_non_file(
            bytes in proptest::collection::vec(any::<u8>(), 0..32),
            use_yaml in any::<bool>(),
        ) {
            let dir = fresh_prop_dir("rti-resolve-cand");
            let ext = if use_yaml { "yaml" } else { "yml" };
            let rel_name = format!("rule.{ext}");
            let full_path = dir.join(&rel_name);
            let opt_path = dir.join("custom.txt");
            let dir_path = dir.join(format!("folder.{ext}"));
            drop(fs::write(&full_path, &bytes));
            drop(fs::write(&opt_path, &bytes));
            drop(fs::create_dir_all(&dir_path));

            if let (Ok(repo), Ok(rel), Ok(abs), Ok(opt), Ok(inline), Ok(missing), Ok(dir_spec)) = (
                WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                CandidateSpec::try_new(rel_name),
                CandidateSpec::try_new(full_path.to_string_lossy().into_owned()),
                CandidateSpec::try_new("custom.txt".to_owned()),
                CandidateSpec::try_new("$X.unwrap()".to_owned()),
                CandidateSpec::try_new(format!("missing.{ext}")),
                CandidateSpec::try_new(format!("folder.{ext}")),
            ) {
                prop_assert_eq!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &rel).ok(),
                    Some(ResolvedCandidateContent::RequiredRuleFile(bytes.clone()))
                );
                prop_assert_eq!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &abs).ok(),
                    Some(ResolvedCandidateContent::RequiredRuleFile(bytes.clone()))
                );
                prop_assert_eq!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::ClippyConfig, &opt).ok(),
                    Some(ResolvedCandidateContent::OptionalFile(bytes))
                );
                prop_assert_eq!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &inline).ok(),
                    Some(ResolvedCandidateContent::Inline)
                );
                prop_assert_eq!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::ClippyConfig, &dir_spec).ok(),
                    Some(ResolvedCandidateContent::Inline)
                );
                let missing_invalid = matches!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &missing),
                    Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                        field: "candidate",
                        ..
                    })
                );
                prop_assert!(missing_invalid);
                let dir_invalid = matches!(
                    resolve_candidate_content(&repo, CandidateDetectorKind::AstGrepRule, &dir_spec),
                    Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                        field: "candidate",
                        ..
                    })
                );
                prop_assert!(dir_invalid);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let locked = dir.join(format!("locked.{ext}"));
                    drop(fs::write(&locked, b"id: lock\n"));
                    if fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).is_ok()
                        && let Ok(locked_spec) = CandidateSpec::try_new(format!("locked.{ext}"))
                    {
                        let res = resolve_candidate_content(
                            &repo,
                            CandidateDetectorKind::AstGrepRule,
                            &locked_spec,
                        );
                        drop(fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)));
                        let is_read_io = matches!(
                            res,
                            Err(symbiote_babl_runner::error::RunnerError::Io {
                                operation: "read candidate rule file",
                                ..
                            })
                        );
                        prop_assert!(is_read_io);
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod measure_candidate_spec_footprint_from_bytes {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn measures_utf8_bytes_or_falls_back_to_inline_spec(
            text in "[a-z0-9 \n]{0,40}",
            spec_name in "[a-z0-9_.-]{1,20}",
        ) {
            if let Ok(spec) = CandidateSpec::try_new(spec_name) {
                prop_assert_eq!(
                    measure_candidate_spec_footprint_from_bytes(&spec, Some(text.as_bytes())),
                    (text.lines().count().max(1), text.len())
                );
                prop_assert_eq!(
                    measure_candidate_spec_footprint_from_bytes(&spec, Some(&[0xffu8, 0xfeu8])),
                    (1, spec.as_str().len())
                );
                prop_assert_eq!(
                    measure_candidate_spec_footprint_from_bytes(&spec, None),
                    (1, spec.as_str().len())
                );
            }
        }
    }
}

mod measure_candidate_spec_footprint {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn resolves_strictly_relative_to_repo_and_never_cwd(
            text in "[a-z0-9 \n]{1,32}",
        ) {
            let dir = fresh_prop_dir("rti-footprint");
            let rule_file = dir.join("rule.yml");
            let bin_file = dir.join("bin.rule");
            drop(fs::write(&rule_file, &text));
            drop(fs::write(&bin_file, [0xffu8, 0xfeu8]));
            if let (Ok(repo), Ok(rel), Ok(abs), Ok(bin), Ok(cwd_only)) = (
                WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                CandidateSpec::try_new("rule.yml".to_owned()),
                CandidateSpec::try_new(rule_file.to_string_lossy().into_owned()),
                CandidateSpec::try_new("bin.rule".to_owned()),
                CandidateSpec::try_new("Cargo.toml".to_owned()),
            ) {
                let expected = (text.lines().count().max(1), text.len());
                prop_assert_eq!(measure_candidate_spec_footprint(&repo, &rel), expected);
                prop_assert_eq!(measure_candidate_spec_footprint(&repo, &abs), expected);
                prop_assert_eq!(measure_candidate_spec_footprint(&repo, &bin), (1, 8));
                prop_assert_eq!(
                    measure_candidate_spec_footprint(&repo, &cwd_only),
                    (1, "Cargo.toml".len())
                );
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod prepare_staged_rule_file_with_io {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn stages_or_fails_closed_and_cleans_up_partial_dir(
            bytes in proptest::collection::vec(any::<u8>(), 0..32),
            owner in 1u32..500u32,
        ) {
            let dir = fresh_prop_dir("rti-stage-io");
            if let (Ok(fix_oid), Some(nz)) = (GitOid::try_new(FIX_OID), NonZeroU32::new(owner)) {
                let temp_id = ManualTempIdPort::new(dir.clone(), nz);
                let ok_res = prepare_staged_rule_file_with_io(
                    &dir,
                    &fix_oid,
                    &temp_id,
                    &bytes,
                    &mut |p| fs::create_dir(p),
                    &mut |p, b| fs::write(p, b),
                );
                prop_assert!(ok_res.is_ok());
                if let Ok(staged) = ok_res {
                    let read_back = fs::read(&staged.rule_path).ok();
                    prop_assert_eq!(read_back.as_deref(), Some(bytes.as_slice()));
                }

                let over_scratch = PathBuf::from(format!("/{}", "a".repeat(4100)));
                prop_assert!(
                    prepare_staged_rule_file_with_io(
                        &over_scratch,
                        &fix_oid,
                        &temp_id,
                        &bytes,
                        &mut |_| Ok(()),
                        &mut |_, _| Ok(()),
                    )
                    .is_err()
                );
                let huge = PathBuf::from(format!("/{}", "a".repeat(4080)));
                prop_assert!(
                    prepare_staged_rule_file_with_io(
                        &huge,
                        &fix_oid,
                        &temp_id,
                        &bytes,
                        &mut |_| Ok(()),
                        &mut |_, _| Ok(()),
                    )
                    .is_err()
                );
                let rel_res = prepare_staged_rule_file_with_io(
                    std::path::Path::new("rel-prop-stage"),
                    &fix_oid,
                    &temp_id,
                    &bytes,
                    &mut |_| Ok(()),
                    &mut |_, _| Ok(()),
                );
                prop_assert!(rel_res.is_ok());
                if let Ok(rel_staged) = rel_res {
                    prop_assert!(rel_staged.rule_path.is_absolute());
                }
                prop_assert!(
                    prepare_staged_rule_file_with_io(
                        &dir,
                        &fix_oid,
                        &temp_id,
                        &bytes,
                        &mut |_| Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "dup")),
                        &mut |_, _| Ok(()),
                    )
                    .is_err()
                );

                let mut created = PathBuf::new();
                let write_err = prepare_staged_rule_file_with_io(
                    &dir,
                    &fix_oid,
                    &temp_id,
                    &bytes,
                    &mut |p| {
                        created = p.to_path_buf();
                        fs::create_dir(p)
                    },
                    &mut |_, _| Err(std::io::Error::other("io")),
                );
                prop_assert!(write_err.is_err());
                prop_assert!(!created.exists());
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod prepare_staged_rule_file {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn isolates_concurrent_owners_and_refuses_collisions(
            bytes_a in proptest::collection::vec(any::<u8>(), 0..32),
            bytes_b in proptest::collection::vec(any::<u8>(), 0..32),
            owner_a in 1u32..500u32,
        ) {
            let dir = fresh_prop_dir("rti-stage");
            if let (Ok(fix_oid), Some(nz_a), Some(nz_b)) = (
                GitOid::try_new(FIX_OID),
                NonZeroU32::new(owner_a),
                NonZeroU32::new(owner_a + 1),
            ) {
                let ta = ManualTempIdPort::new(dir.clone(), nz_a);
                let tb = ManualTempIdPort::new(dir.clone(), nz_b);
                let sa = prepare_staged_rule_file(&dir, &fix_oid, &ta, &bytes_a);
                let sb = prepare_staged_rule_file(&dir, &fix_oid, &tb, &bytes_b);
                prop_assert!(sa.is_ok());
                prop_assert!(sb.is_ok());
                if let (Ok(s1), Ok(s2)) = (sa, sb) {
                    prop_assert_ne!(s1.stage_dir, s2.stage_dir);
                    let read_1 = fs::read(&s1.rule_path).ok();
                    let read_2 = fs::read(&s2.rule_path).ok();
                    prop_assert_eq!(read_1.as_deref(), Some(bytes_a.as_slice()));
                    prop_assert_eq!(read_2.as_deref(), Some(bytes_b.as_slice()));
                }
                let tdup = ManualTempIdPort::new(dir.clone(), nz_a);
                prop_assert!(prepare_staged_rule_file(&dir, &fix_oid, &tdup, &bytes_b).is_err());
                let huge = PathBuf::from("a".repeat(4080));
                prop_assert!(prepare_staged_rule_file(&huge, &fix_oid, &ta, &bytes_a).is_err());
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod classify_unratified_rule_guidance {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn partitions_guidance_and_formats_refusals(
            status in prop::option::of(prop::sample::select(ClaimStatus::members())),
            reject_open in any::<bool>(),
        ) {
            let guidance = classify_unratified_rule_guidance(status);
            match status {
                None => prop_assert_eq!(guidance, UnratifiedRuleGuidance::ProposeFirst),
                Some(s) if s.is_terminal() => {
                    prop_assert_eq!(guidance, UnratifiedRuleGuidance::ReproposeAfterTerminal);
                }
                Some(_) => {
                    prop_assert_eq!(guidance, UnratifiedRuleGuidance::DecideExistingProposal);
                }
            }

            let dir = fresh_prop_dir("rti-unratified-msg");
            let log_file = dir.join("signals.jsonl");
            if let (Ok(fix_commit), Ok(candidate), Ok(repo_path), Ok(scratch_dir), Ok(signal_log), Ok(rule_id), Some(nz)) = (
                GitOid::try_new(FIX_OID),
                CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                RuleId::try_new("team:prop-unratified".to_owned()),
                NonZeroU32::new(41),
            ) {
                let clock = ManualClock::new();
                let temp_id = ManualTempIdPort::new(dir.clone(), nz);
                let opts = BablFBacktestOptions {
                    fix_commit: fix_commit.clone(),
                    candidate,
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    rule_id: Some(rule_id.clone()),
                    repo_path,
                    scratch_dir: Some(scratch_dir),
                    signal_log: Some(signal_log),
                    timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                    stratum: WorkStratum::L2,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    burndown_mode: BurndownMode::QueuePlanTask,
                    plan_file: None,
                    draft_branch: None,
                    autofix_tool: None,
                    format: OutputFormat::Json,
                };
                let mut runner = PropRunner::new(Vec::new());
                let res_none = execute_babl_f_backtest_with_ports(&opts, &mut runner, &clock, &temp_id);
                prop_assert!(res_none.is_err());
                if let Err(err) = res_none {
                    prop_assert!(err.to_string().contains("sym babl-f propose --record"));
                }

                if let (Ok(prop_id), Ok(ruling_id), Ok(sum), Ok(rat)) = (
                    EventId::try_new(13, 1),
                    EventId::try_new(14, 1),
                    SignalSummary::try_new("ban unwrap".to_owned()),
                    RationaleText::try_new("rationale".to_owned()),
                ) && let Ok(payload) = ProposalPayload::try_new(
                    rule_id,
                    PreventionLayer::DeterministicTool,
                    None,
                    sum,
                    rat.clone(),
                    None,
                ) && let Ok(prop_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Proposed,
                    commit_oid: fix_commit.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Proposal(payload),
                }) {
                    let mut log = SignalLog::with_defaults();
                    if let Ok(acc_p) = log.admit(prop_id, prop_ev) {
                        let mut content = format!("{}\n", encode_babl_signal_record(&acc_p));
                        if reject_open
                            && let Ok(parents) = CausalParents::try_new(vec![prop_id])
                            && let Ok(r_ev) = SignalEvent::try_new(SignalEventParams {
                                format_version: FormatVersion::V1,
                                source: SignalSource::HumanRuling,
                                stratum: WorkStratum::L2,
                                status: ClaimStatus::Rejected,
                                commit_oid: fix_commit,
                                affected_crates: AffectedCrates::empty(),
                                linked_tags: LinkedTags::empty(),
                                causal_parents: parents,
                                body: SignalBody::HumanRuling(HumanRulingPayload {
                                    target_event: prop_id,
                                    verdict: HumanVerdict::Rejected,
                                    rationale: rat,
                                    trade_off: None,
                                    rule_transitions: None,
                                }),
                            })
                            && let Ok(acc_r) = log.admit(ruling_id, r_ev)
                        {
                            content.push_str(&encode_babl_signal_record(&acc_r));
                            content.push('\n');
                        }
                        if fs::write(&log_file, content).is_ok() {
                            let res = execute_babl_f_backtest_with_ports(
                                &opts,
                                &mut runner,
                                &clock,
                                &temp_id,
                            );
                            prop_assert!(res.is_err());
                            if let Err(err) = res {
                                let msg = err.to_string();
                                prop_assert!(msg.contains("13:1"));
                                if reject_open {
                                    prop_assert!(msg.contains("sym babl-f propose --record"));
                                } else {
                                    prop_assert!(msg.contains("sym babl-f decide --target 13:1 --verdict accept"));
                                }
                            }
                        }
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod parse_porcelain_changed_files {
    use super::*;

    /// Exact 25 legal single-path `git-status(1)` Porcelain v1 `XY` pairs.
    const SINGLE_STATUSES: [&str; 25] = [
        " M", " T", " A", " D", "M ", "MM", "MT", "MD", "T ", "TM", "TT", "TD", "A ", "AM", "AT",
        "AD", "D ", "DD", "AU", "UD", "UA", "DU", "AA", "UU", "??",
    ];

    /// Exact 10 legal rename/copy `git-status(1)` Porcelain v1 `XY` pairs.
    const RENAME_COPY_STATUSES: [&str; 10] =
        ["R ", "RM", "RT", "RD", " R", "C ", "CM", "CT", "CD", " C"];

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn prop_preserves_arbitrary_non_nul_paths_and_consumes_rename_copy_orig_paths(
            entries in prop::collection::vec(
                (
                    0usize..35,
                    prop::collection::vec(
                        prop::char::any().prop_filter("non-nul", |&c| c != '\0'),
                        1..=24,
                    ).prop_map(|cs| cs.into_iter().collect::<String>()),
                    prop::collection::vec(
                        prop::char::any().prop_filter("non-nul", |&c| c != '\0'),
                        1..=24,
                    ).prop_map(|cs| cs.into_iter().collect::<String>()),
                ),
                0..=8,
            ),
            prefix_space in any::<bool>(),
            suffix_space in any::<bool>(),
        ) {
            let mut stream = String::new();
            let mut expected = Vec::new();
            for (kind_idx, raw_path, orig_path) in entries {
                let mut path = raw_path;
                if prefix_space {
                    path.insert(0, ' ');
                }
                if suffix_space {
                    path.push(' ');
                }
                if kind_idx < SINGLE_STATUSES.len() {
                    let xy = SINGLE_STATUSES[kind_idx];
                    stream.push_str(xy);
                    stream.push(' ');
                    stream.push_str(&path);
                    stream.push('\0');
                } else {
                    let xy = RENAME_COPY_STATUSES[kind_idx - SINGLE_STATUSES.len()];
                    stream.push_str(xy);
                    stream.push(' ');
                    stream.push_str(&path);
                    stream.push('\0');
                    stream.push_str(&orig_path);
                    stream.push('\0');
                }
                expected.push(path);
            }

            let parsed = parse_porcelain_changed_files(&stream);
            prop_assert_eq!(parsed, Ok(expected));
        }

        #[test]
        fn prop_exercises_every_status_code_and_fails_closed_on_malformed_records(
            path in prop_oneof![
                Just(" b/f".to_owned()),
                Just(" ".to_owned()),
                Just("trail ".to_owned()),
                Just("has\"quote.rs".to_owned()),
                Just("café.rs".to_owned()),
                Just("a\nb.rs".to_owned()),
                Just("old -> new".to_owned()),
            ],
            orig in prop_oneof![
                Just("orig.rs".to_owned()),
                Just(" b/orig name.rs".to_owned()),
            ],
        ) {
            prop_assert_eq!(parse_porcelain_changed_files(""), Ok(Vec::new()));

            for xy in SINGLE_STATUSES {
                let s = format!("{xy} {path}\0");
                prop_assert_eq!(parse_porcelain_changed_files(&s), Ok(vec![path.clone()]));
            }
            for xy in RENAME_COPY_STATUSES {
                let s = format!("{xy} {path}\0{orig}\0");
                prop_assert_eq!(parse_porcelain_changed_files(&s), Ok(vec![path.clone()]));

                // Missing <orig_path> and empty <orig_path> fail closed.
                let truncated = format!("{xy} {path}\0");
                prop_assert!(parse_porcelain_changed_files(&truncated).is_err());
                let empty_orig = format!("{xy} {path}\0\0");
                prop_assert!(parse_porcelain_changed_files(&empty_orig).is_err());
            }

            // All 30 excluded tracked XY pairs (unmodified `  ` + 29 impossible pairs) fail closed
            // with both one path field and two path fields (prevents misclassifying an excluded
            // pair as RenameOrCopy).
            let tracked = [' ', 'M', 'T', 'A', 'D', 'R', 'C', 'U'];
            for x in tracked {
                for y in tracked {
                    let xy = format!("{x}{y}");
                    if SINGLE_STATUSES.contains(&xy.as_str())
                        || RENAME_COPY_STATUSES.contains(&xy.as_str())
                    {
                        continue;
                    }
                    for bad in [format!("{xy} {path}\0"), format!("{xy} {path}\0{orig}\0")] {
                        let is_invalid = matches!(
                            parse_porcelain_changed_files(&bad),
                            Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                                field: "git_status",
                                ..
                            })
                        );
                        prop_assert!(
                            is_invalid,
                            "expected impossible tracked XY {:?} ({:?}) to fail",
                            xy,
                            bad
                        );
                    }
                }
            }

            // Missing trailing NUL, trailing garbage, empty path, bad sep, bad XY, non-ASCII header.
            for bad in [
                format!(" M {path}\n"),
                format!(" M {path}\0extra"),
                "\0".to_owned(),
                "M\0".to_owned(),
                " M\0".to_owned(),
                " M \0".to_owned(),
                format!(" MM{path}\0"),
                format!("   {path}\0"),
                format!("?M {path}\0"),
                format!("M? {path}\0"),
                format!("!! {path}\0"),
                format!("!! {path}\0{orig}\0"),
                format!("MU {path}\0"),
                format!("U  {path}\0"),
                format!(" U {path}\0"),
                format!("RU {path}\0"),
                format!("RR {path}\0"),
                format!("X  {path}\0"),
                format!("MX {path}\0"),
                format!("éa/{path}\0"),
                format!("aaé{path}\0"),
                format!("é {path}\0"),
                format!("Mé{path}\0"),
            ] {
                let is_invalid = matches!(
                    parse_porcelain_changed_files(&bad),
                    Err(symbiote_babl_runner::error::RunnerError::InvalidConfig {
                        field: "git_status",
                        ..
                    })
                );
                prop_assert!(is_invalid, "expected InvalidConfig(git_status) for {:?}", bad);
            }
        }
    }
}
