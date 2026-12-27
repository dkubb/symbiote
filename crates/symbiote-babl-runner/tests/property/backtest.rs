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
}

impl PropRunner {
    fn new(steps: Vec<PropStep>) -> Self {
        Self { steps: steps.into() }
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
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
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
            let expected = if kind == CandidateDetectorKind::AstGrepRule {
                AutofixToolKind::AstGrepRewrite
            } else {
                AutofixToolKind::ClippyFix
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
                parse_porcelain_changed_files(" M x.rs\nab\nM   \n"),
                vec!["x.rs".to_owned()]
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
                prop_assert_eq!(s_pat.args.as_slice()[0].as_str(), "run");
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
                let a_yml = autofix_command_spec(
                    AutofixToolKind::AstGrepRewrite,
                    &yml,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(a_yml.args.as_slice()[0].as_str(), "scan");
                let a_yaml = autofix_command_spec(
                    AutofixToolKind::AstGrepRewrite,
                    &yaml,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(a_yaml.args.as_slice()[0].as_str(), "scan");
                let a_pat = autofix_command_spec(
                    AutofixToolKind::AstGrepRewrite,
                    &pat,
                    wd.clone(),
                    &programs,
                );
                prop_assert_eq!(a_pat.args.as_slice()[0].as_str(), "run");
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
                    let porcelain = if has_changes { " M a.rs\n" } else { "" };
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
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(porcelain),
                    ];
                    if has_changes {
                        d_steps.push(PropRunner::ok(""));
                        d_steps.push(PropRunner::ok(""));
                    }
                    d_steps.push(PropRunner::ok(""));
                    d_steps.push(PropRunner::ok(""));
                    let mut dr = PropRunner::new(d_steps);
                    prop_assert!(execute_babl_f_backtest_with_ports(&d_opts, &mut dr, &clock, &temp_id).is_ok());

                    // Protected branch fail-closed
                    let mut prot_opts = d_opts.clone();
                    prot_opts.draft_branch = Some(main_br);
                    let mut pr = PropRunner::new(Vec::new());
                    prop_assert!(execute_babl_f_backtest_with_ports(&prot_opts, &mut pr, &clock, &temp_id).is_err());

                    // DraftBranch failure paths
                    let draft_tails: Vec<Vec<PropStep>> = vec![
                        vec![PropRunner::fail(128, "", "add")],
                        vec![PropRunner::ok(""), PropStep::Env(Err(ProcessFailure::from_error(ProcessError::IoFailed("fix io".to_owned()))))],
                        vec![PropRunner::ok(""), PropRunner::env(1, "", "fix")],
                        vec![PropRunner::ok(""), PropRunner::env(0, "", ""), PropRunner::fail(1, "", "st")],
                        vec![PropRunner::ok(""), PropRunner::env(0, "", ""), PropRunner::ok(" M x.rs\n"), PropRunner::fail(1, "", "add")],
                        vec![PropRunner::ok(""), PropRunner::env(0, "", ""), PropRunner::ok(" M x.rs\n"), PropRunner::ok(""), PropRunner::fail(1, "", "cm")],
                    ];
                    for tail in draft_tails {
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
                            .join(common.scratch_dir_key())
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
                    prop_assert!(
                        execute_babl_f_backtest_with_programs(
                            &q_opts,
                            &mut qr,
                            &clock,
                            &temp_id,
                            BacktestRuntimeBins::DEFAULT
                        )
                        .is_ok()
                    );
                    let mut qf = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::clippy_hit(),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::fail(1, "", "qfail"),
                    ]);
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
                let locked_p = dir.join("locked-u.jsonl");
                drop(fs::write(&locked_p, ""));
                if let Ok(lock_f) = fs::OpenOptions::new().read(true).append(true).open(&locked_p)
                    && let Ok(held_lock) =
                        symbiote_babl_runner::lock_exclusive_file(lock_f, "prop hold programs log")
                    && let Ok(us) =
                        SignalLogPath::try_new(locked_p.to_string_lossy().into_owned())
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

mod detector_command_spec {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn builds_expected_structured_command_specs_for_all_detector_kinds(
            use_yaml_ext in any::<bool>(),
        ) {
            let dir = fresh_prop_dir("rti-det-cmd");
            if let (Ok(programs), Ok(wd), Ok(lint), Ok(rule), Ok(pat), Ok(ver), Ok(chk)) = (
                BacktestPrograms::try_new(BacktestRuntimeBins::DEFAULT),
                parse_backtest_working_dir(dir.to_string_lossy().into_owned()),
                CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                CandidateSpec::try_new(if use_yaml_ext { "r.yaml".to_owned() } else { "r.yml".to_owned() }),
                CandidateSpec::try_new("$X.unwrap()".to_owned()),
                CandidateSpec::try_new("verify".to_owned()),
                CandidateSpec::try_new("glossary".to_owned()),
            ) {
                let clippy = detector_command_spec(CandidateDetectorKind::ClippyConfig, &lint, wd.clone(), &programs);
                prop_assert_eq!(clippy.program.as_str(), "cargo");
                prop_assert!(clippy.args.as_slice().contains(&"--message-format=json".to_owned()));

                let scan = detector_command_spec(CandidateDetectorKind::AstGrepRule, &rule, wd.clone(), &programs);
                prop_assert_eq!(scan.program.as_str(), "ast-grep");
                prop_assert_eq!(scan.args.as_slice()[0].as_str(), "scan");
                prop_assert!(scan.args.as_slice().contains(&"--json=stream".to_owned()));

                let run = detector_command_spec(CandidateDetectorKind::AstGrepRule, &pat, wd.clone(), &programs);
                prop_assert_eq!(run.args.as_slice()[0].as_str(), "run");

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
