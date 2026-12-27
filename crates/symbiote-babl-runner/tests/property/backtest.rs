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

            prop_assert_eq!(count_detector_findings("x", "", true), 0);
            prop_assert_eq!(count_detector_findings("a\nb\n", "", false), 2);
            prop_assert_eq!(count_detector_findings("", "err", false), 1);
            prop_assert_eq!(count_detector_findings("", "", false), 1);

            prop_assert_eq!(extract_catch_witness("ok", "", true), None);
            prop_assert!(extract_catch_witness("", "err\x07x", false).is_some());
            prop_assert!(extract_catch_witness("out", "", false).is_some());
            prop_assert!(extract_catch_witness("", "", false).is_some());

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
                let pre_code = u8::from(pre_caught);
                let post_code = u8::from(post_fp_flag);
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
                    PropRunner::env(pre_code, "", if pre_caught { "caught" } else { "" }),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::ok(""),
                    PropRunner::env(post_code, if post_fp_flag { "fp" } else { "" }, ""),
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
                        PropRunner::env(1, "hit", ""),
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
                            PropRunner::env(1, "hit", ""),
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
                        PropRunner::env(1, "hit", ""),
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
                            PropRunner::env(1, "hit", ""),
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
                    PropRunner::env(1, "h", ""),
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
                    PropRunner::env(1, "h", ""),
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
                        PropRunner::env(1, "h", ""),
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
                        PropRunner::env(1, "h", ""),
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
                                spec.args.as_slice().iter().map(String::as_str).collect();
                            match args.as_slice() {
                                ["-C", _, "worktree", "add", "--detach", path, _] => {
                                    self.added.push((*path).to_owned());
                                    drop(fs::create_dir_all(self.repo.join(path)));
                                    return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
                                }
                                ["-C", _, "worktree", "remove", "--force", path] => {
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
                                PropRunner::env(1, "", "caught"),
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
                    vec![PropRunner::ok(PARENT_OID), PropRunner::ok(""), PropRunner::env(1, "h", ""), PropRunner::ok(""), PropRunner::ok(""), PropRunner::fail(128, "", "post")],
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
                    PropRunner::env(1, "", "caught"),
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
                        PropRunner::env(1, "h", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::env(0, "", ""),
                        PropRunner::ok(""),
                        PropRunner::ok(""),
                        PropRunner::ok("ok"),
                    ]);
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
                            Some("T-BURNDOWN-RULE-UNWRAP")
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
                                    "T-BURNDOWN-RULE-UNWRAP".to_owned(),
                                ]
                            );
                        }
                    }

                    // Idempotent re-run via dag-chart show when task already exists for same rule & candidate
                    if let Ok(explicit_plan) = PlanPath::try_new("explicit/plan.yaml".to_owned()) {
                        let mut reuse_opts = q_opts.clone();
                        reuse_opts.plan_file = Some(explicit_plan);
                        let show_ok_json = format!(
                            r#"{{"id":"T-BURNDOWN-RULE-UNWRAP","title":"Burn down ratified rule rule:unwrap","description":"Apply ratified clippy_config candidate `clippy::unwrap_used` from fix commit {PARENT_OID}"}}"#
                        );
                        let mut qr_reuse = PropRunner::new(vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::env(1, "h", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::env(0, "", ""),
                            PropRunner::ok(""),
                            PropRunner::ok(""),
                            PropRunner::fail(
                                1,
                                "",
                                "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                            ),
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
                                    "T-BURNDOWN-RULE-UNWRAP".to_owned(),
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

                    // Queue failure paths never append observations to the signal log
                    let log_before_qfail = fs::read_to_string(&rat_file).unwrap_or_default();
                    let q_fail_tails: Vec<Vec<PropStep>> = vec![
                        vec![PropStep::Run(Err(ProcessError::IoFailed("add io".to_owned())))],
                        vec![PropRunner::fail(1, "", "qfail")],
                        vec![
                            PropRunner::fail(
                                1,
                                "",
                                "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                            ),
                            PropRunner::ok(
                                r#"{"id":"T-BURNDOWN-RULE-UNWRAP","title":"Different","description":"Different"}"#,
                            ),
                        ],
                        vec![
                            PropRunner::fail(
                                1,
                                "",
                                "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                            ),
                            PropRunner::fail(1, "", "show fail"),
                        ],
                        vec![
                            PropRunner::fail(
                                1,
                                "",
                                "Error: task already exists: T-BURNDOWN-RULE-UNWRAP\n",
                            ),
                            PropStep::Run(Err(ProcessError::IoFailed("show io".to_owned()))),
                        ],
                    ];
                    for tail in q_fail_tails {
                        let mut steps = vec![
                            PropRunner::ok(PARENT_OID),
                            PropRunner::ok(""),
                            PropRunner::env(1, "h", ""),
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
                        PropRunner::env(1, "h", ""),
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
                    let log_before_dfail = fs::read_to_string(&rat_file).unwrap_or_default();
                    let mut df = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::env(1, "h", ""),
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
                        PropRunner::env(1, "h", ""),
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
                let locked_u = dir.join("locked-u.jsonl");
                drop(fs::write(&locked_u, ""));
                if let Ok(lock_f) = fs::OpenOptions::new().read(true).append(true).open(&locked_u)
                    && let Ok(held_lock) = symbiote_babl_runner::lock_exclusive_file(
                        lock_f,
                        "prop hold backtest programs log",
                    )
                    && let Ok(us) = SignalLogPath::try_new(locked_u.to_string_lossy().into_owned())
                {
                    let mut uo = base;
                    uo.signal_log = Some(us);
                    let mut r_u = PropRunner::new(vec![
                        PropRunner::ok(PARENT_OID),
                        PropRunner::ok(""),
                        PropRunner::env(1, "h", ""),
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
            }
            drop(fs::remove_dir_all(&dir));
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
                let spec = dag_chart_add_command_spec(
                    &programs,
                    &plan,
                    &id_seg,
                    "Burn down ratified rule r",
                    "Apply ratified clippy_config candidate `c` from fix commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                );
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
                        id_seg,
                    ]
                );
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
                let spec = dag_chart_show_command_spec(&programs, &plan, &id_seg);
                prop_assert_eq!(spec.program.as_str(), "dag-chart");
                prop_assert!(spec.working_dir.is_none());
                prop_assert_eq!(
                    spec.args.as_slice(),
                    &[
                        "--file".to_owned(),
                        plan.as_str().to_owned(),
                        "show".to_owned(),
                        id_seg,
                    ]
                );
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
