//! CLI orchestration for `sym babl-f backtest` and opt-in sandboxed autofix burn-down.
//!
//! Spins up temporary detached Git worktrees at `<fix-commit>~1` (pre-fix parent)
//! and `<fix-commit>` (post-fix) using injectable [`ProcessRunner`], [`ClockPort`],
//! and [`TempIdPort`] seams, evaluates a candidate detector (`ClippyConfig`,
//! `AstGrepRule`, `XtaskVerifyCheck`, or `GeneratorImprovement`) with an isolated
//! `CARGO_TARGET_DIR`, measures pre-fix catch witness, post-fix false positives,
//! and bounded [`MaintenanceFootprint`], cleans up every scratch worktree
//! unconditionally, durably appends a `FormatVersion::V1`
//! `ToolCandidateBacktested` signal to `--signal-log`, and optionally runs
//! Verus-gated sandboxed burn-down (`QueuePlanTask` via `dag-chart` or
//! `DraftBranch` via `cargo clippy --fix` / `ast-grep --rewrite`) strictly for
//! already-ratified rules without ever mutating `main`.

use core::num::NonZeroU32;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessExit,
    ProcessOutput, ProcessRunner, ProgramName, SharedBuildCacheMode, WorkingDir,
};
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, FootprintBytes,
    FootprintLines, FootprintRuntimeMs, GitOid, LinkedTags, MaintenanceFootprint, RuleId,
    SignalEvent, SignalLog, SignalSummary, WorkStratum, build_backtest_signal_event,
    evaluate_burndown_gate, format_backtest_summary_text,
};
use symbiote_event_log::EventId;
use symbiote_runtime::{ClockPort, TempIdPort, encode_babl_signal_record};

use crate::babl_f::{
    BABLF_BACKTEST_PRODUCER_ID, ProducerHeads, append_line_durably, load_babl_f_signal_log_file,
    next_producer_event_id,
};
use crate::error::RunnerError;
use crate::review::SignalLogPath;
use crate::types::{OutputFormat, PlanPath};
use crate::watch::{
    CommonGitDir, WatchRepoPath, WatchScratchDir, resolve_common_git_dir,
    run_git_command_with_program,
};

/// Subdirectory name under the system temporary directory holding per-repository `sym babl-f backtest` scratch roots.
pub const BACKTEST_SCRATCH_ROOT_DIR_NAME: &str = "symbiote-backtest";

/// Prefix for scratch detached and draft worktree directories created under `scratch_dir`.
pub const BACKTEST_WORKTREE_PREFIX: &str = "symbiote-backtest-wt-";

/// Prefix for isolated `CARGO_TARGET_DIR` directories created under `scratch_dir`.
pub const BACKTEST_TARGET_PREFIX: &str = "symbiote-backtest-target-";

/// Default local repository path evaluated by `sym babl-f backtest` (`"."`).
pub const DEFAULT_BACKTEST_REPO: &str = ".";

/// Default `dag-chart` plan path targeted by `BurndownMode::QueuePlanTask` (`"plan.yaml"`).
pub const DEFAULT_BACKTEST_PLAN_FILE: &str = "plan.yaml";

verin::verus! {
    /// Default per-command timeout in seconds for `sym babl-f backtest` (`300`).
    pub const DEFAULT_BACKTEST_TIMEOUT_SECS: u16 = 300;

    /// Formal proof that [`DEFAULT_BACKTEST_TIMEOUT_SECS`] lies within `CliTimeoutSecs` (`1..=3_600`).
    pub(crate) proof fn lemma_backtest_default_timeout_in_bounds()
        ensures
            1 <= DEFAULT_BACKTEST_TIMEOUT_SECS && DEFAULT_BACKTEST_TIMEOUT_SECS <= 3_600,
    {
    }

    /// Closed three-state outcome of one candidate detector run against a single commit.
    ///
    /// Separates confirmed zero-finding runs ([`Self::Clean`]), runs with positive
    /// matching findings ([`Self::Findings`]), and killed, broken, uncompilable, or
    /// zero-test runs ([`Self::DidNotRun`]) so a non-zero error exit can never
    /// fabricate a backtest catch.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum DetectorRunOutcome {
        /// Detector ran and reported zero matching findings.
        Clean,
        /// Detector ran and reported one or more matching findings (`>= 1`).
        Findings(NonZeroU32),
        /// Detector did not run cleanly (signal kill, tool error, compile error, or zero tests).
        DidNotRun,
    }

    /// Evaluated pre-fix and post-fix backtest pair produced only when both runs executed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct BacktestEvaluation {
        /// Whether the pre-fix detector run reported one or more matching findings.
        pub pre_fix_caught: bool,
        /// Count of matching findings emitted on the post-fix commit (`0` when `Clean`).
        pub post_fix_false_positives: u32,
        /// Verified [`BacktestVerdict`] for this pair.
        pub verdict: BacktestVerdict,
    }

    /// Spec-level classification of a single detector run from its [`ProcessExit`]
    /// and detector-specific execution evidence.
    ///
    /// - Any [`ProcessExit::Signaled`] exit is always [`DetectorRunOutcome::DidNotRun`].
    /// - Exit `0` is [`DetectorRunOutcome::Clean`] iff `confirmed_clean` holds.
    /// - A non-zero exit is [`DetectorRunOutcome::Findings`] iff `finding_exit_allowed`
    ///   holds and `findings` is `Some(count)`.
    /// - Every other exit or unconfirmed output is [`DetectorRunOutcome::DidNotRun`].
    pub open spec fn spec_classify_detector_outcome(
        exit: ProcessExit,
        confirmed_clean: bool,
        finding_exit_allowed: bool,
        findings: Option<NonZeroU32>,
    ) -> DetectorRunOutcome {
        match exit {
            ProcessExit::Signaled => DetectorRunOutcome::DidNotRun,
            ProcessExit::Exited(code) => {
                if code.spec_value() == 0 {
                    if confirmed_clean {
                        DetectorRunOutcome::Clean
                    } else {
                        DetectorRunOutcome::DidNotRun
                    }
                } else if finding_exit_allowed {
                    match findings {
                        Some(count) => DetectorRunOutcome::Findings(count),
                        None => DetectorRunOutcome::DidNotRun,
                    }
                } else {
                    DetectorRunOutcome::DidNotRun
                }
            }
        }
    }

    /// Classify one detector run from its [`ProcessExit`] and parsed execution evidence.
    #[must_use]
    pub const fn classify_detector_outcome(
        exit: ProcessExit,
        confirmed_clean: bool,
        finding_exit_allowed: bool,
        findings: Option<NonZeroU32>,
    ) -> (out: DetectorRunOutcome)
        ensures
            out == spec_classify_detector_outcome(
                exit,
                confirmed_clean,
                finding_exit_allowed,
                findings,
            ),
            (exit == ProcessExit::Signaled) ==> (out == DetectorRunOutcome::DidNotRun),
            (out matches DetectorRunOutcome::Findings(_)) ==> (
                exit != ProcessExit::Signaled
                && !exit.spec_is_success()
                && finding_exit_allowed
                && findings is Some
            ),
            (out == DetectorRunOutcome::Clean) ==> (
                exit.spec_is_success() && confirmed_clean
            ),
    {
        match exit {
            ProcessExit::Signaled => DetectorRunOutcome::DidNotRun,
            ProcessExit::Exited(code) => {
                if code.as_u8() == 0 {
                    if confirmed_clean {
                        DetectorRunOutcome::Clean
                    } else {
                        DetectorRunOutcome::DidNotRun
                    }
                } else if finding_exit_allowed {
                    match findings {
                        Some(count) => DetectorRunOutcome::Findings(count),
                        None => DetectorRunOutcome::DidNotRun,
                    }
                } else {
                    DetectorRunOutcome::DidNotRun
                }
            }
        }
    }

    /// Spec decision combining pre-fix and post-fix [`DetectorRunOutcome`] values.
    ///
    /// Fails closed (`None`) whenever either run is [`DetectorRunOutcome::DidNotRun`],
    /// so a broken detector can never produce a [`BacktestVerdict`] or write a signal.
    pub open spec fn spec_decide_backtest_evaluation(
        pre: DetectorRunOutcome,
        post: DetectorRunOutcome,
    ) -> Option<BacktestEvaluation> {
        match (pre, post) {
            (DetectorRunOutcome::DidNotRun, _) | (_, DetectorRunOutcome::DidNotRun) => None,
            (DetectorRunOutcome::Clean, DetectorRunOutcome::Clean) => Some(BacktestEvaluation {
                pre_fix_caught: false,
                post_fix_false_positives: 0,
                verdict: BacktestVerdict::MissedPreFix,
            }),
            (DetectorRunOutcome::Clean, DetectorRunOutcome::Findings(fp)) => {
                Some(BacktestEvaluation {
                    pre_fix_caught: false,
                    post_fix_false_positives: fp.get(),
                    verdict: BacktestVerdict::MissedPreFix,
                })
            }
            (DetectorRunOutcome::Findings(_), DetectorRunOutcome::Clean) => {
                Some(BacktestEvaluation {
                    pre_fix_caught: true,
                    post_fix_false_positives: 0,
                    verdict: BacktestVerdict::CleanCatch,
                })
            }
            (DetectorRunOutcome::Findings(_), DetectorRunOutcome::Findings(fp)) => {
                Some(BacktestEvaluation {
                    pre_fix_caught: true,
                    post_fix_false_positives: fp.get(),
                    verdict: BacktestVerdict::PostFixFalsePositive,
                })
            }
        }
    }

    /// Decide the [`BacktestEvaluation`] from pre-fix and post-fix [`DetectorRunOutcome`]s,
    /// returning `None` fail-closed whenever either run is [`DetectorRunOutcome::DidNotRun`].
    #[must_use]
    pub const fn decide_backtest_evaluation(
        pre: DetectorRunOutcome,
        post: DetectorRunOutcome,
    ) -> (out: Option<BacktestEvaluation>)
        ensures
            out == spec_decide_backtest_evaluation(pre, post),
            (pre == DetectorRunOutcome::DidNotRun || post == DetectorRunOutcome::DidNotRun)
                <==> (out is None),
            out matches Some(eval) ==> (
                (eval.verdict == BacktestVerdict::CleanCatch)
                    <==> (eval.pre_fix_caught && eval.post_fix_false_positives == 0)
            ),
            out matches Some(eval) ==> (
                (eval.verdict == BacktestVerdict::MissedPreFix) <==> !eval.pre_fix_caught
            ),
            out matches Some(eval) ==> (
                (eval.verdict == BacktestVerdict::PostFixFalsePositive)
                    <==> (eval.pre_fix_caught && eval.post_fix_false_positives > 0)
            ),
            out matches Some(eval) ==> (
                (eval.verdict == BacktestVerdict::CleanCatch)
                    <==> (pre matches DetectorRunOutcome::Findings(_)
                        && post == DetectorRunOutcome::Clean)
            ),
    {
        match (pre, post) {
            (DetectorRunOutcome::DidNotRun, _) | (_, DetectorRunOutcome::DidNotRun) => None,
            (DetectorRunOutcome::Clean, DetectorRunOutcome::Clean) => Some(BacktestEvaluation {
                pre_fix_caught: false,
                post_fix_false_positives: 0,
                verdict: BacktestVerdict::MissedPreFix,
            }),
            (DetectorRunOutcome::Clean, DetectorRunOutcome::Findings(fp)) => {
                Some(BacktestEvaluation {
                    pre_fix_caught: false,
                    post_fix_false_positives: fp.get(),
                    verdict: BacktestVerdict::MissedPreFix,
                })
            }
            (DetectorRunOutcome::Findings(_), DetectorRunOutcome::Clean) => {
                Some(BacktestEvaluation {
                    pre_fix_caught: true,
                    post_fix_false_positives: 0,
                    verdict: BacktestVerdict::CleanCatch,
                })
            }
            (DetectorRunOutcome::Findings(_), DetectorRunOutcome::Findings(fp)) => {
                Some(BacktestEvaluation {
                    pre_fix_caught: true,
                    post_fix_false_positives: fp.get(),
                    verdict: BacktestVerdict::PostFixFalsePositive,
                })
            }
        }
    }

    /// Formal proof that a signaled detector exit never produces `Findings` or `Clean`,
    /// regardless of parsed stdout/stderr evidence flags.
    pub(crate) proof fn lemma_signaled_detector_never_produces_findings(
        confirmed_clean: bool,
        finding_exit_allowed: bool,
        findings: Option<NonZeroU32>,
    )
        ensures
            spec_classify_detector_outcome(
                ProcessExit::Signaled,
                confirmed_clean,
                finding_exit_allowed,
                findings,
            ) == DetectorRunOutcome::DidNotRun,
    {
    }

    /// Formal proof that a `DidNotRun` outcome on either pre-fix or post-fix never
    /// produces a [`BacktestEvaluation`] (so no [`BacktestVerdict`] or signal can be emitted).
    pub(crate) proof fn lemma_did_not_run_never_produces_verdict(
        pre: DetectorRunOutcome,
        post: DetectorRunOutcome,
    )
        requires
            pre == DetectorRunOutcome::DidNotRun || post == DetectorRunOutcome::DidNotRun,
        ensures
            spec_decide_backtest_evaluation(pre, post) is None,
    {
    }
}

/// Classified result of one candidate detector subprocess execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedDetectorRun {
    /// Closed three-state outcome (`Clean`, `Findings(count)`, or `DidNotRun`).
    pub outcome: DetectorRunOutcome,
    /// Bounded single-line printable catch witness when `outcome` is [`DetectorRunOutcome::Findings`].
    pub witness: Option<String>,
}

/// Bounded raw draft branch name supplied to `sym babl-f backtest --draft-branch` (`1..=256` printable bytes).
///
/// Safety against protected branches (`main`, `master`, `HEAD`, etc.) and invalid Git refs is
/// enforced fail-closed by `symbiote_babl::evaluate_burndown_gate` so rejected branch names
/// produce explicit [`BurndownGateStatus::ProtectedBranchForbidden`] diagnostics.
#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DraftBranchName(String);

/// Validated options for `sym babl-f backtest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFBacktestOptions {
    /// Exact fix commit OID whose `<fix-commit>~1` parent and `<fix-commit>` tip are backtested.
    pub fix_commit: GitOid,
    /// Candidate detector specification (lint name, rule file/pattern, check name, or test filter).
    pub candidate: CandidateSpec,
    /// Closed detector mechanism evaluated during the backtest.
    pub detector_kind: CandidateDetectorKind,
    /// Optional explicit candidate [`RuleId`] (derived deterministically when omitted).
    pub rule_id: Option<RuleId>,
    /// Local Git repository path (default `"."`).
    pub repo_path: WatchRepoPath,
    /// Optional scratch root for detached worktrees and isolated `CARGO_TARGET_DIR`s.
    pub scratch_dir: Option<WatchScratchDir>,
    /// Optional explicit path to the append-only `babl-f` JSONL causal signal log.
    pub signal_log: Option<SignalLogPath>,
    /// Per-command wall-clock timeout in seconds (`1..=3_600`).
    pub timeout_secs: CliTimeoutSecs,
    /// Governing [`WorkStratum`] stamped on the emitted observation.
    pub stratum: WorkStratum,
    /// Bounded duplicate-free set of affected workspace crates.
    pub affected_crates: AffectedCrates,
    /// Bounded duplicate-free set of linked Gherkin requirement tags.
    pub linked_tags: LinkedTags,
    /// Opt-in sandboxed autofix burn-down policy (default [`BurndownMode::Disabled`]).
    pub burndown_mode: BurndownMode,
    /// Optional `plan.yaml` path used in [`BurndownMode::QueuePlanTask`].
    pub plan_file: Option<PlanPath>,
    /// Optional isolated draft branch name used in [`BurndownMode::DraftBranch`].
    pub draft_branch: Option<DraftBranchName>,
    /// Optional autofix tool override used in [`BurndownMode::DraftBranch`].
    pub autofix_tool: Option<AutofixToolKind>,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Observable summary of opt-in sandboxed burn-down execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BurndownReport {
    /// Configured [`BurndownMode`].
    pub mode: BurndownMode,
    /// Verified [`BurndownGateStatus`] evaluated before any mutation.
    pub gate_status: BurndownGateStatus,
    /// Automated rewrite tool executed in [`BurndownMode::DraftBranch`], if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofix_tool: Option<AutofixToolKind>,
    /// Plan file targeted in [`BurndownMode::QueuePlanTask`], if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_file: Option<String>,
    /// Tracked task identifier queued via `dag-chart`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_task_id: Option<String>,
    /// Isolated draft branch created in [`BurndownMode::DraftBranch`], if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_branch: Option<String>,
    /// Repository-relative changed files reported on the isolated draft branch.
    pub changed_files: Vec<String>,
}

/// Observable output produced by `sym babl-f backtest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFBacktestOutput {
    /// Updated causal signal log path.
    pub signal_log: SignalLogPath,
    /// Newly admitted causal [`EventId`] of the `ToolCandidateBacktested` signal.
    pub event_id: EventId,
    /// Evaluated fix commit OID.
    pub fix_commit: GitOid,
    /// Resolved `<fix-commit>~1` parent commit OID.
    pub parent_commit: GitOid,
    /// Evaluated [`CandidateDetectorKind`].
    pub detector_kind: CandidateDetectorKind,
    /// Evaluated [`CandidateSpec`].
    pub candidate: CandidateSpec,
    /// Resolved [`RuleId`] linked to the witness and burn-down gate.
    pub rule_id: RuleId,
    /// Whether the candidate detector caught the defect at `<fix-commit>~1`.
    pub pre_fix_caught: bool,
    /// Bounded single-line diagnostic excerpt captured from `<fix-commit>~1`, if caught.
    pub pre_fix_witness: Option<String>,
    /// Count of post-fix false positives emitted at `<fix-commit>`.
    pub post_fix_false_positives: u32,
    /// Verified [`BacktestVerdict`] (`CleanCatch`, `MissedPreFix`, or `PostFixFalsePositive`).
    pub verdict: BacktestVerdict,
    /// Bounded [`MaintenanceFootprint`] metrics measured during execution.
    pub footprint: MaintenanceFootprint,
    /// Number of temporary scratch worktrees removed during this run.
    pub cleaned_worktrees: u32,
    /// Sandboxed burn-down outcome (disabled unless explicitly opted in).
    pub burndown: BurndownReport,
    /// Admitted `ToolCandidateBacktested` [`SignalEvent`].
    pub event: SignalEvent,
}

/// Parse a [`CandidateDetectorKind`] CLI argument accepting hyphenated CLI forms
/// (`clippy-config`, `ast-grep-rule`, `xtask-verify-check`, `generator-improvement`)
/// or canonical wire forms (`clippy_config`, `ast_grep_rule`, `xtask_verify_check`,
/// `generator_improvement`).
///
/// # Errors
///
/// Returns an explanatory error listing valid values on unknown input.
pub fn parse_candidate_detector_kind_arg(raw: &str) -> Result<CandidateDetectorKind, String> {
    match raw.trim_ascii() {
        "clippy-config" | "clippy_config" => Ok(CandidateDetectorKind::ClippyConfig),
        "ast-grep-rule" | "ast_grep_rule" => Ok(CandidateDetectorKind::AstGrepRule),
        "xtask-verify-check" | "xtask_verify_check" => Ok(CandidateDetectorKind::XtaskVerifyCheck),
        "generator-improvement" | "generator_improvement" => {
            Ok(CandidateDetectorKind::GeneratorImprovement)
        }
        _ => Err(
            "expected one of: clippy-config, ast-grep-rule, xtask-verify-check, generator-improvement"
                .to_owned(),
        ),
    }
}

/// Parse an [`AutofixToolKind`] CLI argument accepting hyphenated CLI forms
/// (`clippy-fix`, `ast-grep-rewrite`) or canonical wire forms (`clippy_fix`, `ast_grep_rewrite`).
///
/// # Errors
///
/// Returns an explanatory error listing valid values on unknown input.
pub fn parse_autofix_tool_kind_arg(raw: &str) -> Result<AutofixToolKind, String> {
    match raw.trim_ascii() {
        "clippy-fix" | "clippy_fix" => Ok(AutofixToolKind::ClippyFix),
        "ast-grep-rewrite" | "ast_grep_rewrite" => Ok(AutofixToolKind::AstGrepRewrite),
        _ => Err("expected one of: clippy-fix, ast-grep-rewrite".to_owned()),
    }
}

/// Parse a [`BurndownMode`] CLI argument accepting hyphenated CLI forms
/// (`disabled`, `queue-plan-task`, `draft-branch`) or canonical wire forms
/// (`disabled`, `queue_plan_task`, `draft_branch`).
///
/// # Errors
///
/// Returns an explanatory error listing valid values on unknown input.
pub fn parse_burndown_mode_arg(raw: &str) -> Result<BurndownMode, String> {
    match raw.trim_ascii() {
        "disabled" => Ok(BurndownMode::Disabled),
        "queue-plan-task" | "queue_plan_task" => Ok(BurndownMode::QueuePlanTask),
        "draft-branch" | "draft_branch" => Ok(BurndownMode::DraftBranch),
        _ => Err("expected one of: disabled, queue-plan-task, draft-branch".to_owned()),
    }
}

fn backtest_err(field: &'static str, detail: impl Into<String>) -> RunnerError {
    RunnerError::InvalidConfig { field, detail: detail.into() }
}

/// Injectable executable names and rule prefix for deterministic testing of
/// program resolution and default rule-id derivation.
#[derive(Debug, Clone, Copy)]
pub struct BacktestRuntimeBins<'a> {
    /// Cargo executable name.
    pub cargo: &'a str,
    /// `ast-grep` executable name.
    pub ast_grep: &'a str,
    /// `dag-chart` executable name.
    pub dag_chart: &'a str,
    /// Prefix used when deriving default rule IDs.
    pub rule_prefix: &'a str,
}

impl BacktestRuntimeBins<'static> {
    /// Default production executable names and rule prefix.
    pub const DEFAULT: Self = Self {
        cargo: "cargo",
        ast_grep: "ast-grep",
        dag_chart: "dag-chart",
        rule_prefix: "backtest",
    };
}

/// Validated executable names resolved once at entry for a backtest invocation.
#[derive(Debug, Clone)]
pub struct BacktestPrograms {
    cargo: ProgramName,
    ast_grep: ProgramName,
    dag_chart: ProgramName,
}

impl BacktestPrograms {
    /// Validate and resolve executable program names from `bins`.
    ///
    /// # Errors
    ///
    /// Returns [`RunnerError::InvalidConfig`] when any executable name is invalid.
    pub fn try_new(bins: BacktestRuntimeBins<'_>) -> Result<Self, RunnerError> {
        let cargo = ProgramName::try_new(bins.cargo.to_owned())
            .map_err(|err| backtest_err("program", err.to_string()))?;
        let ast_grep = ProgramName::try_new(bins.ast_grep.to_owned())
            .map_err(|err| backtest_err("program", err.to_string()))?;
        let dag_chart = ProgramName::try_new(bins.dag_chart.to_owned())
            .map_err(|err| backtest_err("program", err.to_string()))?;
        Ok(Self { cargo, ast_grep, dag_chart })
    }
}

/// Parse a validated [`WorkingDir`] for backtest worktree execution.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`WorkingDir`] bounds.
pub fn parse_backtest_working_dir(raw: String) -> Result<WorkingDir, RunnerError> {
    WorkingDir::try_new(raw).map_err(|err| backtest_err("working_dir", err.to_string()))
}

/// Parse a validated [`WatchRepoPath`] for backtest repository operations.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`WatchRepoPath`] bounds.
pub fn parse_backtest_repo_path(raw: String) -> Result<WatchRepoPath, RunnerError> {
    WatchRepoPath::try_new(raw).map_err(|err| backtest_err("repo", err.to_string()))
}

/// Parse a validated [`RuleId`] for backtest observations.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`RuleId`] bounds.
pub fn parse_backtest_rule_id(raw: String) -> Result<RuleId, RunnerError> {
    RuleId::try_new(raw).map_err(|err| backtest_err("rule_id", err.to_string()))
}

/// Parse a validated [`SignalSummary`] for backtest observations.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`SignalSummary`] bounds.
pub fn parse_backtest_summary(raw: String) -> Result<SignalSummary, RunnerError> {
    SignalSummary::try_new(raw).map_err(|err| backtest_err("summary", err.to_string()))
}

/// Admit a backtest [`SignalEvent`] into `log` and return `(EventId, encoded_json)`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if ID allocation or causal admission fails.
pub fn admit_and_encode_backtest_event(
    log: &mut SignalLog,
    heads: &mut ProducerHeads,
    event: SignalEvent,
) -> Result<(EventId, String), RunnerError> {
    let event_id = next_producer_event_id(heads, BABLF_BACKTEST_PRODUCER_ID)?;
    let accepted = log
        .admit(event_id, event)
        .map_err(|refusal| backtest_err("backtest", format!("refused: {refusal:?}")))?;
    let encoded = encode_babl_signal_record(&accepted);
    let admitted_id = accepted.id();
    let _ = heads.insert(*admitted_id.producer(), (*admitted_id.seq(), admitted_id));
    Ok((admitted_id, encoded))
}

/// Clamp a `usize` finding count into `u32` saturating at `u32::MAX`.
#[must_use]
pub fn clamp_finding_count(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Return the default [`AutofixToolKind`] paired with `kind`.
#[must_use]
pub fn default_autofix_tool_for(kind: CandidateDetectorKind) -> AutofixToolKind {
    match kind {
        CandidateDetectorKind::AstGrepRule => AutofixToolKind::AstGrepRewrite,
        CandidateDetectorKind::ClippyConfig
        | CandidateDetectorKind::XtaskVerifyCheck
        | CandidateDetectorKind::GeneratorImprovement => AutofixToolKind::ClippyFix,
    }
}

fn slugify_ascii_token(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        let _ = out.pop();
    }
    if out.is_empty() { "candidate".to_owned() } else { out }
}

/// Derive a deterministic default [`RuleId`] from `prefix`, `kind`, and `candidate`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the derived rule identifier violates bounds.
pub fn derive_default_rule_id_with_prefix(
    prefix: &str,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
) -> Result<RuleId, RunnerError> {
    let slug = slugify_ascii_token(candidate.as_str(), 80);
    parse_backtest_rule_id(format!("{prefix}:{}:{slug}", kind.as_str()))
}

/// Derive a deterministic `dag-chart` burn-down task ID from `rule_id`.
#[must_use]
pub fn derive_burndown_task_id(rule_id: &RuleId) -> String {
    let slug = slugify_ascii_token(rule_id.as_str(), 48).to_ascii_uppercase();
    format!("T-BURNDOWN-{slug}")
}

/// Measure `(spec_lines, spec_bytes)` of a candidate detector spec file or inline spec.
#[must_use]
pub fn measure_candidate_spec_footprint(
    repo_path: &WatchRepoPath,
    candidate: &CandidateSpec,
) -> (usize, usize) {
    let direct = Path::new(candidate.as_str());
    let candidate_path = if direct.is_file() {
        Some(direct.to_path_buf())
    } else {
        let joined = Path::new(repo_path.as_str()).join(candidate.as_str());
        joined.is_file().then_some(joined)
    };
    if let Some(path) = candidate_path
        && let Ok(content) = fs::read_to_string(path)
    {
        return (content.lines().count().max(1), content.len());
    }
    (candidate.as_str().lines().count().max(1), candidate.as_str().len())
}

/// Construct a validated [`MaintenanceFootprint`] from measured backtest metrics.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when any metric overflows its bounded domain.
pub fn build_maintenance_footprint(
    spec_lines: usize,
    spec_bytes: usize,
    pre_ms: u64,
    post_ms: u64,
    kind: CandidateDetectorKind,
) -> Result<MaintenanceFootprint, RunnerError> {
    let lines_u32 = u32::try_from(spec_lines)
        .map_err(|_| backtest_err("footprint", "spec line count overflow"))?;
    let bytes_u32 = u32::try_from(spec_bytes)
        .map_err(|_| backtest_err("footprint", "spec byte size overflow"))?;
    let pre_u32 = u32::try_from(pre_ms)
        .map_err(|_| backtest_err("footprint", "pre-fix runtime_ms overflow"))?;
    let post_u32 = u32::try_from(post_ms)
        .map_err(|_| backtest_err("footprint", "post-fix runtime_ms overflow"))?;

    let spec_lines = FootprintLines::try_new(lines_u32)
        .map_err(|err| backtest_err("footprint", err.to_string()))?;
    let spec_bytes = FootprintBytes::try_new(bytes_u32)
        .map_err(|err| backtest_err("footprint", err.to_string()))?;
    let pre_fix_runtime_ms = FootprintRuntimeMs::try_new(pre_u32)
        .map_err(|err| backtest_err("footprint", err.to_string()))?;
    let post_fix_runtime_ms = FootprintRuntimeMs::try_new(post_u32)
        .map_err(|err| backtest_err("footprint", err.to_string()))?;

    Ok(MaintenanceFootprint {
        spec_lines,
        spec_bytes,
        pre_fix_runtime_ms,
        post_fix_runtime_ms,
        external_dependencies: kind.default_external_dependencies(),
    })
}

fn sanitize_single_line(raw: &str) -> String {
    raw.trim_ascii().chars().filter(|ch| !ch.is_control()).take(256).collect()
}

fn first_non_empty_sanitized_line(primary: &str, fallback: &str) -> Option<String> {
    let text = if primary.trim_ascii().is_empty() { fallback } else { primary };
    text.lines().map(sanitize_single_line).find(|line| !line.is_empty())
}

fn nonzero_finding_count(count: usize) -> Option<NonZeroU32> {
    NonZeroU32::new(clamp_finding_count(count))
}

fn nonzero_finding_count_u64(count: u64) -> Option<NonZeroU32> {
    NonZeroU32::new(u32::try_from(count).unwrap_or(u32::MAX))
}

fn normalize_lint_name(raw: &str) -> String {
    raw.trim_ascii()
        .chars()
        .map(|ch| if ch == '-' { '_' } else { ch.to_ascii_lowercase() })
        .collect()
}

fn clippy_message_matches_candidate(msg: &Value, target_lint: &str) -> bool {
    let code_matches = msg
        .get("code")
        .and_then(|code| code.get("code"))
        .and_then(Value::as_str)
        .is_some_and(|code| normalize_lint_name(code) == target_lint);
    if code_matches {
        return true;
    }
    msg.get("children").and_then(Value::as_array).is_some_and(|children| {
        children.iter().any(|child| {
            child.get("message").and_then(Value::as_str).is_some_and(|text| {
                let norm = normalize_lint_name(text);
                norm.contains("requested on the command line with") && norm.contains(target_lint)
            })
        })
    })
}

fn parse_clippy_findings(
    candidate: &CandidateSpec,
    stdout: &str,
) -> (Option<NonZeroU32>, Option<String>) {
    let target_lint = normalize_lint_name(candidate.as_str());
    let mut count = 0usize;
    let mut witness: Option<String> = None;
    for line in stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = val.get("message") else {
            continue;
        };
        if msg.get("level").and_then(Value::as_str) != Some("error")
            || !clippy_message_matches_candidate(msg, &target_lint)
        {
            continue;
        }
        count = count.saturating_add(1);
        if witness.is_none() {
            let rendered = msg
                .get("rendered")
                .and_then(Value::as_str)
                .and_then(|text| first_non_empty_sanitized_line(text, ""));
            let summary = msg
                .get("message")
                .and_then(Value::as_str)
                .map(sanitize_single_line)
                .filter(|line| !line.is_empty());
            witness = rendered.or(summary);
        }
    }
    (nonzero_finding_count(count), witness)
}

fn format_ast_grep_json_witness(obj: &Value) -> Option<String> {
    let file = obj.get("file").and_then(Value::as_str).filter(|s| !s.is_empty());
    let line_num = obj
        .get("range")
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .map(|l| l.saturating_add(1));
    let detail = obj
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim_ascii().is_empty())
        .or_else(|| {
            obj.get("ruleId").and_then(Value::as_str).filter(|s| !s.trim_ascii().is_empty())
        })
        .or_else(|| obj.get("text").and_then(Value::as_str).filter(|s| !s.trim_ascii().is_empty()));
    let formatted = match (file, line_num, detail) {
        (Some(f), Some(l), Some(d)) => format!("{f}:{l}: {d}"),
        (Some(f), None, Some(d)) => format!("{f}: {d}"),
        (_, _, Some(d)) => d.to_owned(),
        (Some(f), _, None) => f.to_owned(),
        (None, _, None) => return None,
    };
    let sanitized = sanitize_single_line(&formatted);
    (!sanitized.is_empty()).then_some(sanitized)
}

fn parse_ast_grep_error_summary_count(text: &str) -> Option<NonZeroU32> {
    for line in text.lines() {
        if let Some(after) = line.trim_ascii().strip_prefix("Error:")
            && let Some((num_part, _)) = after.split_once("error(s) found in code")
            && let Ok(parsed) = num_part.trim_ascii().parse::<u32>()
            && let Some(nz) = NonZeroU32::new(parsed)
        {
            return Some(nz);
        }
    }
    None
}

fn parse_ast_grep_findings(output: &ProcessOutput) -> (Option<NonZeroU32>, Option<String>) {
    let trimmed_stdout = output.stdout.trim_ascii();
    if trimmed_stdout.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed_stdout)
    {
        let mut count = 0usize;
        let mut witness = None;
        for item in &items {
            if item.is_object() {
                count = count.saturating_add(1);
                if witness.is_none() {
                    witness = format_ast_grep_json_witness(item);
                }
            }
        }
        return (nonzero_finding_count(count), witness);
    }

    let mut stream_count = 0usize;
    let mut witness = None;
    for line in output.stdout.lines() {
        if let Ok(val) = serde_json::from_str::<Value>(line)
            && val.is_object()
        {
            stream_count = stream_count.saturating_add(1);
            if witness.is_none() {
                witness = format_ast_grep_json_witness(&val);
            }
        }
    }
    if let Some(nz) = nonzero_finding_count(stream_count) {
        return (Some(nz), witness);
    }

    let summary_count = parse_ast_grep_error_summary_count(&output.stderr)
        .or_else(|| parse_ast_grep_error_summary_count(&output.stdout));
    let count = summary_count.unwrap_or(NonZeroU32::MIN);
    let fallback_witness = first_non_empty_sanitized_line(&output.stderr, &output.stdout);
    (Some(count), fallback_witness)
}

fn parse_cargo_test_counts(stdout: &str) -> (u64, u64) {
    let mut passed = 0u64;
    let mut failed = 0u64;
    for line in stdout.lines() {
        let Some(after_prefix) = line.trim_ascii().strip_prefix("test result:") else {
            continue;
        };
        let Some((_, stats)) = after_prefix.split_once('.') else {
            continue;
        };
        for seg in stats.split(';') {
            let trimmed = seg.trim_ascii();
            if let Some(num) = trimmed.strip_suffix(" passed") {
                if let Ok(n) = num.trim_ascii().parse::<u64>() {
                    passed = passed.saturating_add(n);
                }
            } else if let Some(num) = trimmed.strip_suffix(" failed")
                && let Ok(n) = num.trim_ascii().parse::<u64>()
            {
                failed = failed.saturating_add(n);
            }
        }
    }
    (passed, failed)
}

fn extract_cargo_test_failure_witness(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .map(sanitize_single_line)
        .find(|line| line.starts_with("test ") && line.ends_with("... FAILED"))
        .or_else(|| {
            stdout
                .lines()
                .map(sanitize_single_line)
                .find(|line| line.starts_with("test result: FAILED"))
        })
}

const XTASK_INVOCATION_ERROR_MARKERS: &[&str] =
    &["unknown verify check", "unknown argument", "unexpected argument", "unrecognized", "usage:"];

fn has_xtask_invocation_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    XTASK_INVOCATION_ERROR_MARKERS.iter().any(|marker| lower.contains(marker))
}

fn parse_xtask_verify_findings(
    candidate: &CandidateSpec,
    output: &ProcessOutput,
) -> (Option<NonZeroU32>, Option<String>) {
    let spec = candidate.as_str();
    let is_all_verify = spec == "verify";
    let has_verify_failure = output.stderr.contains("xtask `verify` failed:")
        || output.stdout.contains("xtask `verify` failed:");
    let mentions_candidate =
        is_all_verify || output.stderr.contains(spec) || output.stdout.contains(spec);
    let is_invocation_error =
        has_xtask_invocation_error(&output.stderr) || has_xtask_invocation_error(&output.stdout);
    if has_verify_failure && mentions_candidate && !is_invocation_error {
        let witness = output
            .stderr
            .lines()
            .chain(output.stdout.lines())
            .map(sanitize_single_line)
            .find(|line| line.contains("xtask `verify` failed:"));
        (Some(NonZeroU32::MIN), witness)
    } else {
        (None, None)
    }
}

/// Classify a detector subprocess [`ProcessOutput`] into a closed [`DetectorRunOutcome`]
/// and optional catch witness according to `kind` and `candidate`.
///
/// Signal terminations (`ProcessExit::Signaled`), unsupported exit codes, compile errors,
/// unreadable rule files, zero-test runs, and unconfirmed `xtask verify` runs classify as
/// [`DetectorRunOutcome::DidNotRun`].
#[must_use]
pub fn classify_detector_run(
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    output: &ProcessOutput,
) -> ClassifiedDetectorRun {
    let exit_code = output.exit.exit_code().map(symbiote_adapter_cli::ExitCode::as_u8);
    let (confirmed_clean, finding_exit_allowed, findings, witness) = match kind {
        CandidateDetectorKind::ClippyConfig => {
            let finding_exit_allowed = exit_code == Some(101);
            let (findings, witness) = if finding_exit_allowed {
                parse_clippy_findings(candidate, &output.stdout)
            } else {
                (None, None)
            };
            (true, finding_exit_allowed, findings, witness)
        }
        CandidateDetectorKind::AstGrepRule => {
            let finding_exit_allowed = exit_code == Some(1);
            let (findings, witness) =
                if finding_exit_allowed { parse_ast_grep_findings(output) } else { (None, None) };
            (true, finding_exit_allowed, findings, witness)
        }
        CandidateDetectorKind::XtaskVerifyCheck => {
            let spec = candidate.as_str();
            let confirmed_clean = if spec == "verify" {
                output.stdout.contains("verify: passed")
            } else {
                let expected = format!("verify: passed {spec}");
                output.stdout.lines().any(|line| line.trim_ascii() == expected)
            };
            let finding_exit_allowed = exit_code == Some(1);
            let (findings, witness) = if finding_exit_allowed {
                parse_xtask_verify_findings(candidate, output)
            } else {
                (None, None)
            };
            (confirmed_clean, finding_exit_allowed, findings, witness)
        }
        CandidateDetectorKind::GeneratorImprovement => {
            let (passed, failed) = parse_cargo_test_counts(&output.stdout);
            let confirmed_clean = passed > 0 && failed == 0;
            let finding_exit_allowed = exit_code == Some(101);
            let findings =
                if finding_exit_allowed { nonzero_finding_count_u64(failed) } else { None };
            let witness = findings.and_then(|_| extract_cargo_test_failure_witness(&output.stdout));
            (confirmed_clean, finding_exit_allowed, findings, witness)
        }
    };
    let outcome =
        classify_detector_outcome(output.exit, confirmed_clean, finding_exit_allowed, findings);
    let final_witness = match outcome {
        DetectorRunOutcome::Findings(_) => Some(
            witness
                .or_else(|| first_non_empty_sanitized_line(&output.stderr, &output.stdout))
                .unwrap_or_else(|| format!("{} detector reported findings", kind.as_str())),
        ),
        DetectorRunOutcome::Clean | DetectorRunOutcome::DidNotRun => None,
    };
    ClassifiedDetectorRun { outcome, witness: final_witness }
}

fn format_detector_did_not_run_error(
    side: &'static str,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    output: &ProcessOutput,
) -> RunnerError {
    let excerpt = first_non_empty_sanitized_line(&output.stderr, &output.stdout)
        .unwrap_or_else(|| "no detector output".to_owned());
    RunnerError::Io {
        operation: "evaluate backtest detector",
        detail: format!(
            "{side}-fix {} detector `{}` did not run (exit {}): {excerpt}",
            kind.as_str(),
            candidate.as_str(),
            output.exit,
        ),
    }
}

fn is_yaml_rule_path(spec: &str) -> bool {
    Path::new(spec)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml"))
}

/// Build the bounded [`CommandSpec`] for evaluating `kind` against `worktree_dir`.
#[must_use]
pub fn detector_command_spec(
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    worktree_dir: WorkingDir,
    programs: &BacktestPrograms,
) -> CommandSpec {
    let spec = candidate.as_str();
    let (program, args) = match kind {
        CandidateDetectorKind::ClippyConfig => (
            programs.cargo.clone(),
            CommandArgs::from_array([
                "clippy".to_owned(),
                "--workspace".to_owned(),
                "--all-targets".to_owned(),
                "--message-format=json".to_owned(),
                "--".to_owned(),
                "-D".to_owned(),
                spec.to_owned(),
            ]),
        ),
        CandidateDetectorKind::AstGrepRule => {
            if is_yaml_rule_path(spec) {
                (
                    programs.ast_grep.clone(),
                    CommandArgs::from_array([
                        "scan".to_owned(),
                        "--rule".to_owned(),
                        spec.to_owned(),
                        "--error".to_owned(),
                        "--json=stream".to_owned(),
                        ".".to_owned(),
                    ]),
                )
            } else {
                (
                    programs.ast_grep.clone(),
                    CommandArgs::from_array([
                        "run".to_owned(),
                        "--pattern".to_owned(),
                        spec.to_owned(),
                        "--lang".to_owned(),
                        "rust".to_owned(),
                        "--error".to_owned(),
                        ".".to_owned(),
                    ]),
                )
            }
        }
        CandidateDetectorKind::XtaskVerifyCheck => {
            if spec == "verify" {
                (
                    programs.cargo.clone(),
                    CommandArgs::from_array(["xtask".to_owned(), "verify".to_owned()]),
                )
            } else {
                (
                    programs.cargo.clone(),
                    CommandArgs::from_array([
                        "xtask".to_owned(),
                        "verify".to_owned(),
                        "--check".to_owned(),
                        spec.to_owned(),
                    ]),
                )
            }
        }
        CandidateDetectorKind::GeneratorImprovement => (
            programs.cargo.clone(),
            CommandArgs::from_array(["test".to_owned(), "--workspace".to_owned(), spec.to_owned()]),
        ),
    };
    CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir: Some(worktree_dir) }
}

/// Build the bounded [`CommandSpec`] for running sandboxed autofix `tool` in `worktree_dir`.
#[must_use]
pub fn autofix_command_spec(
    tool: AutofixToolKind,
    candidate: &CandidateSpec,
    worktree_dir: WorkingDir,
    programs: &BacktestPrograms,
) -> CommandSpec {
    let spec = candidate.as_str();
    let (program, args) = match tool {
        AutofixToolKind::ClippyFix => (
            programs.cargo.clone(),
            CommandArgs::from_array([
                "clippy".to_owned(),
                "--fix".to_owned(),
                "--allow-dirty".to_owned(),
                "--allow-staged".to_owned(),
                "--workspace".to_owned(),
                "--all-targets".to_owned(),
                "--".to_owned(),
                "-W".to_owned(),
                spec.to_owned(),
            ]),
        ),
        AutofixToolKind::AstGrepRewrite => {
            if is_yaml_rule_path(spec) {
                (
                    programs.ast_grep.clone(),
                    CommandArgs::from_array([
                        "scan".to_owned(),
                        "--rule".to_owned(),
                        spec.to_owned(),
                        "--update-all".to_owned(),
                        ".".to_owned(),
                    ]),
                )
            } else {
                (
                    programs.ast_grep.clone(),
                    CommandArgs::from_array([
                        "run".to_owned(),
                        "--pattern".to_owned(),
                        spec.to_owned(),
                        "--lang".to_owned(),
                        "rust".to_owned(),
                        "--update-all".to_owned(),
                        ".".to_owned(),
                    ]),
                )
            }
        }
    };
    CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir: Some(worktree_dir) }
}

fn load_or_empty_signal_log(
    path: &SignalLogPath,
) -> Result<(SignalLog, ProducerHeads), RunnerError> {
    load_babl_f_signal_log_file(Path::new(path.as_str()), true)
}

fn create_dir_checked(path: &Path, operation: &'static str) -> Result<(), RunnerError> {
    fs::create_dir_all(path).map_err(|err| RunnerError::Io { operation, detail: err.to_string() })
}

fn resolve_backtest_scratch_dir(
    opts: &BablFBacktestOptions,
    common_git_dir: Option<&CommonGitDir>,
    runner: &mut dyn ProcessRunner,
    temp_id: &dyn TempIdPort,
) -> Result<PathBuf, RunnerError> {
    let path = if let Some(dir) = &opts.scratch_dir {
        PathBuf::from(dir.as_str())
    } else {
        let temp_dir = temp_id.temp_dir();
        let derived = match common_git_dir {
            Some(common) => {
                common.default_scratch_dir_under(&temp_dir, BACKTEST_SCRATCH_ROOT_DIR_NAME)?
            }
            None => resolve_common_git_dir(runner, &opts.repo_path, opts.timeout_secs)?
                .default_scratch_dir_under(&temp_dir, BACKTEST_SCRATCH_ROOT_DIR_NAME)?,
        };
        PathBuf::from(derived.as_str())
    };
    create_dir_checked(&path, "create backtest scratch directory")?;
    Ok(path)
}

fn remove_scratch_worktree(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    worktree_path: &Path,
    timeout: CliTimeoutSecs,
) {
    let wt_str = worktree_path.to_string_lossy().into_owned();
    drop(run_git_command_with_program(
        runner,
        "git",
        repo_path,
        vec!["worktree".to_owned(), "remove".to_owned(), "--force".to_owned(), wt_str],
        timeout,
    ));
    drop(fs::remove_dir_all(worktree_path));
    drop(run_git_command_with_program(
        runner,
        "git",
        repo_path,
        vec!["worktree".to_owned(), "prune".to_owned()],
        timeout,
    ));
}

fn resolve_parent_commit_oid(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    fix_commit: &GitOid,
    timeout: CliTimeoutSecs,
) -> Result<GitOid, RunnerError> {
    let rev = format!("{}~1^{{commit}}", fix_commit.as_str());
    let stdout = run_git_command_with_program(
        runner,
        "git",
        repo_path,
        vec!["rev-parse".to_owned(), "--verify".to_owned(), rev],
        timeout,
    )?;
    GitOid::try_new(&stdout).map_err(|err| {
        backtest_err("fix", format!("invalid parent commit OID from git rev-parse: {err}"))
    })
}

fn run_with_isolated_target(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    spec: &CommandSpec,
    target_dir: &WorkingDir,
    timeout: CliTimeoutSecs,
) -> Result<(ProcessOutput, u64), RunnerError> {
    let env_policy = ChildEnvPolicy::minimal()
        .with_build_cache(SharedBuildCacheMode::SharedTargetDir(target_dir.clone()));
    let started = clock.now();
    let result = runner.run_with_env_policy(spec, &env_policy, Some(timeout), None, None);
    let elapsed_ms = clock.now().saturating_duration_since(started);
    let output = result
        .map_err(|err| RunnerError::Io {
            operation: "run backtest command",
            detail: format!("{err:?}"),
        })?
        .ok_or_else(|| RunnerError::Io {
            operation: "run backtest command",
            detail: "command returned without captured output".to_owned(),
        })?;
    Ok((output, elapsed_ms))
}

/// Allocate and create an isolated `CARGO_TARGET_DIR` under `scratch_dir`.
///
/// # Errors
///
/// Returns [`RunnerError`] if path validation or directory creation fails.
pub fn prepare_isolated_target_dir(
    scratch_dir: &Path,
    fix_commit: &GitOid,
    temp_id: &dyn TempIdPort,
) -> Result<(PathBuf, WorkingDir), RunnerError> {
    let short_oid = &fix_commit.as_str()[..12];
    let target_suffix = format!("{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let target_path = scratch_dir.join(format!("{BACKTEST_TARGET_PREFIX}{target_suffix}"));
    let target_dir = parse_backtest_working_dir(target_path.to_string_lossy().into_owned())?;
    create_dir_checked(&target_path, "create isolated backtest target directory")?;
    Ok((target_path, target_dir))
}

/// Pin a temporary detached worktree at `commit_oid`, run the candidate detector,
/// and remove the scratch worktree unconditionally.
///
/// # Errors
///
/// Returns [`RunnerError`] if worktree setup or detector execution fails.
#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing detached worktree pin, detector execution, and guaranteed cleanup"
)]
pub fn evaluate_commit_in_detached_worktree(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    programs: &BacktestPrograms,
    repo_path: &WatchRepoPath,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    label: &str,
    commit_oid: &GitOid,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    timeout: CliTimeoutSecs,
    cleaned_worktrees: &mut u32,
) -> Result<(ProcessOutput, u64), RunnerError> {
    let short_oid = &commit_oid.as_str()[..12];
    let suffix = format!("{label}-{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let wt_path = scratch_dir.join(format!("{BACKTEST_WORKTREE_PREFIX}{suffix}"));
    let wt_dir = parse_backtest_working_dir(wt_path.to_string_lossy().into_owned())?;

    let add_res = run_git_command_with_program(
        runner,
        "git",
        repo_path,
        vec![
            "worktree".to_owned(),
            "add".to_owned(),
            "--detach".to_owned(),
            wt_dir.as_str().to_owned(),
            commit_oid.as_str().to_owned(),
        ],
        timeout,
    );
    if let Err(err) = add_res {
        remove_scratch_worktree(runner, repo_path, &wt_path, timeout);
        *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
        return Err(err);
    }

    let spec = detector_command_spec(kind, candidate, wt_dir, programs);
    let exec_res = run_with_isolated_target(runner, clock, &spec, target_dir, timeout);

    remove_scratch_worktree(runner, repo_path, &wt_path, timeout);
    *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
    exec_res
}

/// Parse repository-relative changed file paths from `git status --porcelain` stdout.
#[must_use]
pub fn parse_porcelain_changed_files(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim_end_matches('\r');
            if trimmed.len() <= 3 {
                return None;
            }
            let path = trimmed[3..].trim();
            (!path.is_empty()).then(|| path.to_owned())
        })
        .collect()
}

fn execute_queue_plan_task_burndown(
    runner: &mut dyn ProcessRunner,
    programs: &BacktestPrograms,
    opts: &BablFBacktestOptions,
    rule_id: &RuleId,
) -> Result<BurndownReport, RunnerError> {
    let plan_file = opts
        .plan_file
        .as_ref()
        .map_or_else(|| DEFAULT_BACKTEST_PLAN_FILE.to_owned(), |p| p.as_str().to_owned());
    let task_id = derive_burndown_task_id(rule_id);
    let title = format!("Burn down ratified rule {}", rule_id.as_str());
    let description = format!(
        "Apply ratified {} candidate `{}` from fix commit {}",
        opts.detector_kind.as_str(),
        opts.candidate.as_str(),
        opts.fix_commit.as_str(),
    );
    let spec = CommandSpec {
        program: programs.dag_chart.clone(),
        args: CommandArgs::from_array([
            "task".to_owned(),
            "add".to_owned(),
            "--file".to_owned(),
            plan_file.clone(),
            "--id".to_owned(),
            task_id.clone(),
            "--title".to_owned(),
            title,
            "--description".to_owned(),
            description,
        ]),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let output = runner.run_with_timeout(&spec, opts.timeout_secs).map_err(|err| {
        RunnerError::Io { operation: "run dag-chart burn-down task queue", detail: err.to_string() }
    })?;
    if !output.exit.is_success() {
        return Err(RunnerError::Io {
            operation: "run dag-chart burn-down task queue",
            detail: format!(
                "dag-chart exited with {}: {}",
                output.exit,
                output.stderr.trim_ascii()
            ),
        });
    }
    Ok(BurndownReport {
        mode: BurndownMode::QueuePlanTask,
        gate_status: BurndownGateStatus::Permitted,
        autofix_tool: None,
        plan_file: Some(plan_file),
        queued_task_id: Some(task_id),
        draft_branch: None,
        changed_files: Vec::new(),
    })
}

/// Execute sandboxed draft-branch autofix burn-down in an isolated worktree.
///
/// # Errors
///
/// Returns [`RunnerError`] if worktree creation, autofix execution, or commit fails.
#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing isolated draft branch worktree creation, autofix execution, and unconditional cleanup"
)]
pub fn execute_draft_branch_burndown(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    programs: &BacktestPrograms,
    opts: &BablFBacktestOptions,
    rule_id: &RuleId,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    branch_name: &str,
    cleaned_worktrees: &mut u32,
) -> Result<BurndownReport, RunnerError> {
    let tool = opts.autofix_tool.unwrap_or_else(|| default_autofix_tool_for(opts.detector_kind));
    let short_oid = &opts.fix_commit.as_str()[..12];
    let suffix = format!("draft-{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let wt_path = scratch_dir.join(format!("{BACKTEST_WORKTREE_PREFIX}{suffix}"));
    let wt_dir = parse_backtest_working_dir(wt_path.to_string_lossy().into_owned())?;

    let add_res = run_git_command_with_program(
        runner,
        "git",
        &opts.repo_path,
        vec![
            "worktree".to_owned(),
            "add".to_owned(),
            "-b".to_owned(),
            branch_name.to_owned(),
            wt_dir.as_str().to_owned(),
            opts.fix_commit.as_str().to_owned(),
        ],
        opts.timeout_secs,
    );
    if let Err(err) = add_res {
        remove_scratch_worktree(runner, &opts.repo_path, &wt_path, opts.timeout_secs);
        *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
        return Err(err);
    }

    let wt_repo = parse_backtest_repo_path(wt_dir.as_str().to_owned());
    let work_res = wt_repo.and_then(|draft_repo| {
        let fix_spec = autofix_command_spec(tool, &opts.candidate, wt_dir, programs);
        let (fix_out, _) =
            run_with_isolated_target(runner, clock, &fix_spec, target_dir, opts.timeout_secs)?;
        if !fix_out.exit.is_success() {
            return Err(RunnerError::Io {
                operation: "run sandboxed autofix burn-down",
                detail: format!(
                    "autofix exited with {}: {}",
                    fix_out.exit,
                    fix_out.stderr.trim_ascii()
                ),
            });
        }
        let porcelain = run_git_command_with_program(
            runner,
            "git",
            &draft_repo,
            vec!["status".to_owned(), "--porcelain".to_owned()],
            opts.timeout_secs,
        )?;
        let changed_files = parse_porcelain_changed_files(&porcelain);
        if !changed_files.is_empty() {
            drop(run_git_command_with_program(
                runner,
                "git",
                &draft_repo,
                vec!["add".to_owned(), "-A".to_owned()],
                opts.timeout_secs,
            )?);
            let commit_msg =
                format!("Refactor apply ratified {} autofix burn-down", rule_id.as_str());
            drop(run_git_command_with_program(
                runner,
                "git",
                &draft_repo,
                vec!["commit".to_owned(), "-m".to_owned(), commit_msg],
                opts.timeout_secs,
            )?);
        }
        Ok(changed_files)
    });

    remove_scratch_worktree(runner, &opts.repo_path, &wt_path, opts.timeout_secs);
    *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
    let changed_files = work_res?;

    Ok(BurndownReport {
        mode: BurndownMode::DraftBranch,
        gate_status: BurndownGateStatus::Permitted,
        autofix_tool: Some(tool),
        plan_file: None,
        queued_task_id: None,
        draft_branch: Some(branch_name.to_owned()),
        changed_files,
    })
}

enum VerifiedBurndownPlan<'a> {
    Disabled,
    QueuePlanTask,
    DraftBranch(&'a str),
}

struct EvaluatedBacktest {
    pre_fix_caught: bool,
    pre_fix_witness: Option<String>,
    post_fix_false_positives: u32,
    verdict: BacktestVerdict,
    footprint: MaintenanceFootprint,
    event: SignalEvent,
}

/// Build a validated `ToolCandidateBacktested` [`SignalEvent`] from evaluated metrics.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `summary_text` violates [`SignalSummary`] bounds.
pub fn build_backtest_event_from_summary(
    opts: &BablFBacktestOptions,
    rule_id: &RuleId,
    pre_fix_caught: bool,
    post_fix_false_positives: u32,
    summary_text: String,
) -> Result<SignalEvent, RunnerError> {
    let summary = parse_backtest_summary(summary_text)?;
    Ok(build_backtest_signal_event(BacktestEventParams {
        fix_commit: opts.fix_commit.clone(),
        detector_kind: opts.detector_kind,
        rule_id: rule_id.clone(),
        stratum: opts.stratum,
        pre_fix_caught,
        post_fix_false_positives,
        summary,
        affected_crates: opts.affected_crates.clone(),
        linked_tags: opts.linked_tags.clone(),
        causal_parents: CausalParents::empty(),
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper evaluating pre-fix and post-fix worktrees and building the backtest observation"
)]
fn run_pre_and_post_backtest(
    opts: &BablFBacktestOptions,
    rule_id: &RuleId,
    parent_commit: &GitOid,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    programs: &BacktestPrograms,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    cleaned_worktrees: &mut u32,
) -> Result<EvaluatedBacktest, RunnerError> {
    let (pre_out, pre_ms) = evaluate_commit_in_detached_worktree(
        runner,
        clock,
        temp_id,
        programs,
        &opts.repo_path,
        scratch_dir,
        target_dir,
        "pre",
        parent_commit,
        opts.detector_kind,
        &opts.candidate,
        opts.timeout_secs,
        cleaned_worktrees,
    )?;
    let pre_classified = classify_detector_run(opts.detector_kind, &opts.candidate, &pre_out);
    if decide_backtest_evaluation(pre_classified.outcome, DetectorRunOutcome::Clean).is_none() {
        return Err(format_detector_did_not_run_error(
            "pre",
            opts.detector_kind,
            &opts.candidate,
            &pre_out,
        ));
    }

    let (post_out, post_ms) = evaluate_commit_in_detached_worktree(
        runner,
        clock,
        temp_id,
        programs,
        &opts.repo_path,
        scratch_dir,
        target_dir,
        "post",
        &opts.fix_commit,
        opts.detector_kind,
        &opts.candidate,
        opts.timeout_secs,
        cleaned_worktrees,
    )?;
    let post_classified = classify_detector_run(opts.detector_kind, &opts.candidate, &post_out);
    let Some(eval) = decide_backtest_evaluation(pre_classified.outcome, post_classified.outcome)
    else {
        return Err(format_detector_did_not_run_error(
            "post",
            opts.detector_kind,
            &opts.candidate,
            &post_out,
        ));
    };

    let pre_fix_caught = eval.pre_fix_caught;
    let pre_fix_witness = pre_classified.witness;
    let post_fix_false_positives = eval.post_fix_false_positives;
    let verdict = eval.verdict;
    let (spec_lines, spec_bytes) =
        measure_candidate_spec_footprint(&opts.repo_path, &opts.candidate);
    let footprint =
        build_maintenance_footprint(spec_lines, spec_bytes, pre_ms, post_ms, opts.detector_kind)?;

    let summary_text = format_backtest_summary_text(
        opts.detector_kind,
        rule_id,
        &opts.fix_commit,
        pre_fix_caught,
        post_fix_false_positives,
        footprint,
    );
    build_backtest_event_from_summary(
        opts,
        rule_id,
        pre_fix_caught,
        post_fix_false_positives,
        summary_text,
    )
    .map(|event| EvaluatedBacktest {
        pre_fix_caught,
        pre_fix_witness,
        post_fix_false_positives,
        verdict,
        footprint,
        event,
    })
}

/// Execute `sym babl-f backtest` using injectable [`ProcessRunner`], [`ClockPort`],
/// and [`TempIdPort`] seams.
///
/// # Errors
///
/// Returns [`RunnerError`] fail-closed if `--signal-log` decoding fails, burn-down
/// authorization fails (`UnratifiedRule` or `ProtectedBranchForbidden`), parent
/// commit resolution fails, worktree creation or detector execution fails, or
/// durable log persistence fails. Every temporary worktree and isolated target
/// directory is cleaned up before returning.
pub fn execute_babl_f_backtest_with_ports(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
) -> Result<BablFBacktestOutput, RunnerError> {
    execute_babl_f_backtest_with_programs(
        opts,
        runner,
        clock,
        temp_id,
        BacktestRuntimeBins::DEFAULT,
    )
}

fn resolve_burndown_plan<'a>(
    log: &SignalLog,
    rule_id: &RuleId,
    burndown_mode: BurndownMode,
    draft_branch: Option<&'a str>,
) -> Result<VerifiedBurndownPlan<'a>, RunnerError> {
    let gate_status = evaluate_burndown_gate(log, rule_id, burndown_mode, draft_branch);
    match (burndown_mode, gate_status, draft_branch) {
        (BurndownMode::Disabled, _, _) => Ok(VerifiedBurndownPlan::Disabled),
        (BurndownMode::QueuePlanTask, BurndownGateStatus::Permitted, _) => {
            Ok(VerifiedBurndownPlan::QueuePlanTask)
        }
        (BurndownMode::DraftBranch, BurndownGateStatus::Permitted, Some(branch)) => {
            Ok(VerifiedBurndownPlan::DraftBranch(branch))
        }
        _ => Err(backtest_err(
            "burndown",
            format!(
                "sandboxed burn-down refused by gate `{}` for rule `{}`",
                gate_status.as_str(),
                rule_id.as_str(),
            ),
        )),
    }
}

/// Execute `sym babl-f backtest` with explicitly injected executable names.
///
/// # Errors
///
/// Returns [`RunnerError`] if program resolution, worktree evaluation, signal
/// persistence, or burn-down gating fails.
pub fn execute_babl_f_backtest_with_programs(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    bins: BacktestRuntimeBins<'_>,
) -> Result<BablFBacktestOutput, RunnerError> {
    let programs = BacktestPrograms::try_new(bins)?;
    let (common_git_dir, signal_log) = if let Some(explicit) = &opts.signal_log {
        (None, explicit.clone())
    } else {
        let common = resolve_common_git_dir(runner, &opts.repo_path, opts.timeout_secs)?;
        let log = common.default_signal_log_path()?;
        (Some(common), log)
    };
    let (mut log, mut heads) = load_or_empty_signal_log(&signal_log)?;
    let rule_id = match &opts.rule_id {
        Some(explicit) => explicit.clone(),
        None => derive_default_rule_id_with_prefix(
            bins.rule_prefix,
            opts.detector_kind,
            &opts.candidate,
        )?,
    };

    let draft_branch_str = opts.draft_branch.as_ref().map(DraftBranchName::as_str);
    let burndown_plan =
        resolve_burndown_plan(&log, &rule_id, opts.burndown_mode, draft_branch_str)?;

    let parent_commit =
        resolve_parent_commit_oid(runner, &opts.repo_path, &opts.fix_commit, opts.timeout_secs)?;
    let scratch_dir = resolve_backtest_scratch_dir(opts, common_git_dir.as_ref(), runner, temp_id)?;
    let (target_path, target_dir) =
        prepare_isolated_target_dir(&scratch_dir, &opts.fix_commit, temp_id)?;

    let mut cleaned_worktrees = 0u32;
    let eval_res = (|| {
        let eval = run_pre_and_post_backtest(
            opts,
            &rule_id,
            &parent_commit,
            &scratch_dir,
            &target_dir,
            &programs,
            runner,
            clock,
            temp_id,
            &mut cleaned_worktrees,
        )?;
        let (event_id, encoded) =
            admit_and_encode_backtest_event(&mut log, &mut heads, eval.event.clone())?;
        append_line_durably(Path::new(signal_log.as_str()), &encoded)?;

        let burndown = match burndown_plan {
            VerifiedBurndownPlan::Disabled => BurndownReport {
                mode: BurndownMode::Disabled,
                gate_status: BurndownGateStatus::Disabled,
                autofix_tool: None,
                plan_file: None,
                queued_task_id: None,
                draft_branch: None,
                changed_files: Vec::new(),
            },
            VerifiedBurndownPlan::QueuePlanTask => {
                execute_queue_plan_task_burndown(runner, &programs, opts, &rule_id)?
            }
            VerifiedBurndownPlan::DraftBranch(branch) => execute_draft_branch_burndown(
                runner,
                clock,
                temp_id,
                &programs,
                opts,
                &rule_id,
                &scratch_dir,
                &target_dir,
                branch,
                &mut cleaned_worktrees,
            )?,
        };

        Ok(BablFBacktestOutput {
            signal_log,
            event_id,
            fix_commit: opts.fix_commit.clone(),
            parent_commit,
            detector_kind: opts.detector_kind,
            candidate: opts.candidate.clone(),
            rule_id,
            pre_fix_caught: eval.pre_fix_caught,
            pre_fix_witness: eval.pre_fix_witness,
            post_fix_false_positives: eval.post_fix_false_positives,
            verdict: eval.verdict,
            footprint: eval.footprint,
            cleaned_worktrees,
            burndown,
            event: eval.event,
        })
    })();

    drop(fs::remove_dir_all(&target_path));
    eval_res
}

#[cfg(test)]
#[path = "../tests/unit/backtest.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/backtest.rs"]
mod proptests;
