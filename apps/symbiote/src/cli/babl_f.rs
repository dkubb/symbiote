//! Command-line arguments, value parsers, and validators for `sym babl-f`
//! (`report`, `propose`, `decide`, and `backtest`).

use core::str::FromStr as _;

use clap::{ArgAction, Args, Subcommand};
use symbiote_adapter_cli::CliTimeoutSecs;
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BurndownMode, CandidateDetectorKind, CandidateSpec, CrateName,
    GitOid, HumanVerdict, LinkedTags, MutationExitCheck, PreventionLayer, RationaleText,
    RequirementTag, RuleId, WorkStratum,
};
use symbiote_babl_runner::{
    BablFBacktestOptions, BablFCommand, BablFDecideOptions, BablFProposeOptions, BablFRecordMode,
    BablFReportOptions, BablFTradeOffInput, DEFAULT_BACKTEST_REPO, DEFAULT_BACKTEST_TIMEOUT_SECS,
    DEFAULT_WATCH_REPO, DraftBranchName, OutputFormat, PlanPath, PreferencesPath,
    SignalLogPath as ReviewSignalLogPath, WatchRepoPath, WatchScratchDir,
    parse_autofix_tool_kind_arg, parse_burndown_mode_arg, parse_candidate_detector_kind_arg,
    parse_event_id_arg, parse_human_verdict_arg,
};
use symbiote_event_log::EventId;

use super::review::{
    parse_preferences_path_value, parse_review_signal_log_path_value, parse_work_stratum_value,
};
use super::run::parse_plan_path_value;
use super::types::CliParseError;
use super::watch::{parse_watch_repo_path_value, parse_watch_scratch_dir_value};

#[derive(Args, Debug)]
pub(super) struct ClapBablFArgs {
    #[command(subcommand)]
    pub(super) subcommand: ClapBablFSubcommand,
}

#[derive(Subcommand, Debug)]
pub(super) enum ClapBablFSubcommand {
    /// Inspect causal signal clusters, preference alignment, and orthogonal challenges read-only.
    Report(ClapBablFReportArgs),
    /// Rank promotion and compaction proposals alongside orthogonal challenges.
    Propose(ClapBablFProposeArgs),
    /// Record an explicit human ruling and preference transition into the causal signal log.
    Decide(ClapBablFDecideArgs),
    /// Backtest a candidate detector against `<fix-commit>~1` and `<fix-commit>` in detached worktrees.
    Backtest(ClapBablFBacktestArgs),
}

#[derive(Args, Debug)]
pub(super) struct ClapBablFReportArgs {
    /// Local Git repository path used when --signal-log is omitted (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    pub(super) repo: WatchRepoPath,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    pub(super) signal_log: Option<ReviewSignalLogPath>,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    pub(super) preferences: Option<PreferencesPath>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapBablFProposeArgs {
    /// Local Git repository path used when --signal-log is omitted (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    pub(super) repo: WatchRepoPath,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    pub(super) signal_log: Option<ReviewSignalLogPath>,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    pub(super) preferences: Option<PreferencesPath>,
    /// Optional explicit 40-hex Git commit OID stamped on synthesized proposals.
    #[arg(long, value_parser = parse_git_oid_value)]
    pub(super) commit: Option<GitOid>,
    /// Append newly synthesized proposal signals durably to --signal-log.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) record: bool,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapBablFDecideArgs {
    /// Local Git repository path used when --signal-log is omitted (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    pub(super) repo: WatchRepoPath,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    pub(super) signal_log: Option<ReviewSignalLogPath>,
    /// Causal parent event identifier to rule on (producer:seq).
    #[arg(long, required = true, value_parser = parse_event_id_arg)]
    pub(super) target: EventId,
    /// Explicit human verdict (accept, modify, supersede, reject, contest, defer).
    #[arg(long, required = true, value_parser = parse_human_verdict_arg)]
    pub(super) verdict: HumanVerdict,
    /// Bounded human rationale explaining the ruling.
    #[arg(long, required = true, value_parser = parse_rationale_text_value)]
    pub(super) rationale: RationaleText,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    pub(super) preferences: Option<PreferencesPath>,
    /// Optional explicit 40-hex Git commit OID stamped on the human ruling signal.
    #[arg(long, value_parser = parse_git_oid_value)]
    pub(super) commit: Option<GitOid>,
    /// Optional older preference rule identifier superseded or retired by this ruling.
    #[arg(long, value_parser = parse_rule_id_value)]
    pub(super) supersedes: Option<RuleId>,
    /// Prevailing rule identifier for a trade-off case study.
    #[arg(long = "winning-rule", value_parser = parse_rule_id_value)]
    pub(super) winning_rule: Option<RuleId>,
    /// Yielding rule identifier for a trade-off case study.
    #[arg(long = "yielding-rule", value_parser = parse_rule_id_value)]
    pub(super) yielding_rule: Option<RuleId>,
    /// Rationale explaining why the winning rule prevailed in the trade-off case study.
    #[arg(long = "trade-off-why", value_parser = parse_rationale_text_value)]
    pub(super) trade_off_why: Option<RationaleText>,
    /// Situational context for the trade-off case study.
    #[arg(long = "trade-off-context", value_parser = parse_rationale_text_value)]
    pub(super) trade_off_context: Option<RationaleText>,
    /// Stronger replacement prevention layer for a retirement mutation exit check.
    #[arg(long = "replacement-layer", value_parser = parse_prevention_layer_value)]
    pub(super) replacement_layer: Option<PreventionLayer>,
    /// Weaker retired prevention layer for a retirement mutation exit check.
    #[arg(long = "retired-layer", value_parser = parse_prevention_layer_value)]
    pub(super) retired_layer: Option<PreventionLayer>,
    /// Number of mutants evaluated by the retirement mutation exit check.
    #[arg(long = "mutants-tested", value_parser = parse_u32_value)]
    pub(super) mutants_tested: Option<u32>,
    /// Number of mutants killed by the retirement mutation exit check.
    #[arg(long = "mutants-killed", value_parser = parse_u32_value)]
    pub(super) mutants_killed: Option<u32>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapBablFBacktestArgs {
    /// Exact Git fix commit OID whose `<fix-commit>~1` parent and `<fix-commit>` tip are evaluated.
    #[arg(long, required = true, value_parser = parse_git_oid_value)]
    pub(super) fix: GitOid,
    /// Candidate detector specification (Clippy lint, ast-grep rule/pattern, verify check, or test filter).
    #[arg(long, required = true, value_parser = parse_candidate_spec_value)]
    pub(super) candidate: CandidateSpec,
    /// Closed detector mechanism evaluated by this backtest.
    #[arg(long, value_parser = parse_candidate_detector_kind_arg)]
    pub(super) kind: Option<CandidateDetectorKind>,
    /// Optional explicit candidate rule identifier (derived deterministically when omitted).
    #[arg(long = "rule-id", value_parser = parse_rule_id_value)]
    pub(super) rule_id: Option<RuleId>,
    /// Local Git repository path (default ".").
    #[arg(long, default_value = DEFAULT_BACKTEST_REPO, value_parser = parse_watch_repo_path_value)]
    pub(super) repo: WatchRepoPath,
    /// Optional scratch root for detached worktrees and isolated target directories.
    #[arg(long = "scratch-dir", value_parser = parse_watch_scratch_dir_value)]
    pub(super) scratch_dir: Option<WatchScratchDir>,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    pub(super) signal_log: Option<ReviewSignalLogPath>,
    /// Per-command wall-clock timeout in seconds (1..=3600, default 300).
    #[arg(long = "timeout-secs", value_parser = parse_backtest_timeout_secs_value)]
    pub(super) timeout_secs: Option<CliTimeoutSecs>,
    /// Governing Work Stratum for the backtest observation (default L2).
    #[arg(long, value_parser = parse_work_stratum_value)]
    pub(super) stratum: Option<WorkStratum>,
    /// Repeatable affected workspace crate names bound to this observation.
    #[arg(long = "crate", action = ArgAction::Append, value_parser = parse_crate_name_value)]
    pub(super) crates: Vec<CrateName>,
    /// Repeatable linked Gherkin requirement tags bound to this observation.
    #[arg(long = "tag", action = ArgAction::Append, value_parser = parse_requirement_tag_value)]
    pub(super) tags: Vec<RequirementTag>,
    /// Opt-in sandboxed burn-down mode (disabled, queue-plan-task, draft-branch).
    #[arg(long, value_parser = parse_burndown_mode_arg)]
    pub(super) burndown: Option<BurndownMode>,
    /// Optional plan.yaml path used when --burndown queue-plan-task is enabled.
    #[arg(long = "plan-file", value_parser = parse_plan_path_value)]
    pub(super) plan_file: Option<PlanPath>,
    /// Isolated draft branch name required when --burndown draft-branch is enabled.
    #[arg(long = "draft-branch", value_parser = parse_draft_branch_name_value)]
    pub(super) draft_branch: Option<DraftBranchName>,
    /// Autofix rewrite tool used when --burndown draft-branch is enabled.
    #[arg(long = "autofix-tool", value_parser = parse_autofix_tool_kind_arg)]
    pub(super) autofix_tool: Option<AutofixToolKind>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

fn parse_git_oid_value(raw: &str) -> Result<GitOid, String> {
    GitOid::try_new(raw).map_err(|err| err.to_string())
}

fn parse_rule_id_value(raw: &str) -> Result<RuleId, String> {
    RuleId::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_rationale_text_value(raw: &str) -> Result<RationaleText, String> {
    RationaleText::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_prevention_layer_value(raw: &str) -> Result<PreventionLayer, String> {
    PreventionLayer::parse(raw).map_err(|_| {
        "expected one of: type_shape, boundary_proof, deterministic_tool, evaluation, guidance"
            .to_owned()
    })
}

fn parse_u32_value(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>().map_err(|err| err.to_string())
}

fn parse_candidate_spec_value(raw: &str) -> Result<CandidateSpec, String> {
    CandidateSpec::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_backtest_timeout_secs_value(raw: &str) -> Result<CliTimeoutSecs, String> {
    CliTimeoutSecs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_crate_name_value(raw: &str) -> Result<CrateName, String> {
    CrateName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_requirement_tag_value(raw: &str) -> Result<RequirementTag, String> {
    RequirementTag::parse(raw).map_err(|err| err.to_string())
}

fn parse_draft_branch_name_value(raw: &str) -> Result<DraftBranchName, String> {
    DraftBranchName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn build_babl_f_trade_off(
    winning: Option<RuleId>,
    yielding: Option<RuleId>,
    why: Option<RationaleText>,
    context: Option<RationaleText>,
) -> Result<Option<BablFTradeOffInput>, CliParseError> {
    match (winning, yielding, why, context) {
        (None, None, None, None) => Ok(None),
        (Some(winning_rule), Some(yielding_rule), Some(why), Some(context)) => {
            Ok(Some(BablFTradeOffInput { winning_rule, yielding_rule, why, context }))
        }
        (None, _, _, _) => Err(CliParseError::MissingRequiredFlag("--winning-rule")),
        (_, None, _, _) => Err(CliParseError::MissingRequiredFlag("--yielding-rule")),
        (_, _, None, _) => Err(CliParseError::MissingRequiredFlag("--trade-off-why")),
        (_, _, _, None) => Err(CliParseError::MissingRequiredFlag("--trade-off-context")),
    }
}

fn build_babl_f_retirement_gate(
    replacement: Option<PreventionLayer>,
    retired: Option<PreventionLayer>,
    tested: Option<u32>,
    killed: Option<u32>,
) -> Result<Option<MutationExitCheck>, CliParseError> {
    match (replacement, retired, tested, killed) {
        (None, None, None, None) => Ok(None),
        (
            Some(replacement_layer),
            Some(retired_layer),
            Some(mutants_tested),
            Some(mutants_killed),
        ) => Ok(Some(MutationExitCheck {
            replacement_layer,
            retired_layer,
            mutants_tested,
            mutants_killed,
            witness: None,
        })),
        (None, _, _, _) => Err(CliParseError::MissingRequiredFlag("--replacement-layer")),
        (_, None, _, _) => Err(CliParseError::MissingRequiredFlag("--retired-layer")),
        (_, _, None, _) => Err(CliParseError::MissingRequiredFlag("--mutants-tested")),
        (_, _, _, None) => Err(CliParseError::MissingRequiredFlag("--mutants-killed")),
    }
}

pub(super) fn build_babl_f_command(args: ClapBablFArgs) -> Result<BablFCommand, CliParseError> {
    match args.subcommand {
        ClapBablFSubcommand::Report(sub) => Ok(BablFCommand::Report(BablFReportOptions {
            repo_path: sub.repo,
            signal_log: sub.signal_log,
            preferences: sub.preferences,
            format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapBablFSubcommand::Propose(sub) => Ok(BablFCommand::Propose(BablFProposeOptions {
            repo_path: sub.repo,
            signal_log: sub.signal_log,
            preferences: sub.preferences,
            commit_oid: sub.commit,
            record_mode: if sub.record {
                BablFRecordMode::AppendToLog
            } else {
                BablFRecordMode::DryRun
            },
            format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapBablFSubcommand::Decide(sub) => {
            let trade_off = build_babl_f_trade_off(
                sub.winning_rule,
                sub.yielding_rule,
                sub.trade_off_why,
                sub.trade_off_context,
            )?;
            let retirement_gate = build_babl_f_retirement_gate(
                sub.replacement_layer,
                sub.retired_layer,
                sub.mutants_tested,
                sub.mutants_killed,
            )?;
            Ok(BablFCommand::Decide(Box::new(BablFDecideOptions {
                repo_path: sub.repo,
                signal_log: sub.signal_log,
                target_event: sub.target,
                verdict: sub.verdict,
                rationale: sub.rationale,
                preferences: sub.preferences,
                commit_oid: sub.commit,
                supersedes_rule: sub.supersedes,
                trade_off,
                retirement_gate,
                format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
            })))
        }
        ClapBablFSubcommand::Backtest(sub) => build_babl_f_backtest_options(sub),
    }
}

fn build_babl_f_backtest_options(
    sub: ClapBablFBacktestArgs,
) -> Result<BablFCommand, CliParseError> {
    let burndown_mode = sub.burndown.unwrap_or(BurndownMode::Disabled);
    if burndown_mode != BurndownMode::QueuePlanTask && sub.plan_file.is_some() {
        return Err(CliParseError::ConflictingFlags { first: "--plan-file", second: "--burndown" });
    }
    if burndown_mode != BurndownMode::DraftBranch && sub.draft_branch.is_some() {
        return Err(CliParseError::ConflictingFlags {
            first: "--draft-branch",
            second: "--burndown",
        });
    }
    if burndown_mode != BurndownMode::DraftBranch && sub.autofix_tool.is_some() {
        return Err(CliParseError::ConflictingFlags {
            first: "--autofix-tool",
            second: "--burndown",
        });
    }
    if burndown_mode == BurndownMode::DraftBranch && sub.draft_branch.is_none() {
        return Err(CliParseError::MissingRequiredFlag("--draft-branch"));
    }

    let affected_crates =
        AffectedCrates::try_new(sub.crates).map_err(|err| CliParseError::InvalidFlagValue {
            flag: "--crate",
            value: String::new(),
            detail: err.to_string(),
        })?;
    let linked_tags =
        LinkedTags::try_new(sub.tags).map_err(|err| CliParseError::InvalidFlagValue {
            flag: "--tag",
            value: String::new(),
            detail: err.to_string(),
        })?;

    Ok(BablFCommand::Backtest(Box::new(BablFBacktestOptions {
        fix_commit: sub.fix,
        candidate: sub.candidate,
        detector_kind: sub.kind.unwrap_or(CandidateDetectorKind::ClippyConfig),
        rule_id: sub.rule_id,
        repo_path: sub.repo,
        scratch_dir: sub.scratch_dir,
        signal_log: sub.signal_log,
        timeout_secs: sub
            .timeout_secs
            .unwrap_or_else(CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>),
        stratum: sub.stratum.unwrap_or(WorkStratum::L2),
        affected_crates,
        linked_tags,
        burndown_mode,
        plan_file: sub.plan_file,
        draft_branch: sub.draft_branch,
        autofix_tool: sub.autofix_tool,
        format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
    })))
}
