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
//! `DraftBranch` via `cargo clippy --fix` / `ast-grep scan --update-all`) strictly for
//! already-ratified rules without ever mutating `main`.

use core::num::NonZeroU32;
use core::sync::atomic::{AtomicBool, Ordering};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArg, CommandArgs, CommandArgsError, CommandChar,
    CommandSpec, CommandStdin, ProcessExit, ProcessOutput, ProcessRunner, ProgramName,
    SharedBuildCacheMode, ShortCommandArg, WorkingDir, short_command_arg, static_command_arg,
};
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, ClaimStatus, FootprintBytes,
    FootprintLines, FootprintRuntimeMs, GitOid, LinkedTags, MaintenanceFootprint, ProposalPayload,
    ReproWitness, RuleId, SignalBody, SignalEvent, SignalLog, SignalSummary, WorkStratum,
    build_backtest_signal_event, classify_draft_branch_name, evaluate_burndown_gate,
    format_backtest_summary_text, latest_rule_proposal,
};
use symbiote_event_log::EventId;
use symbiote_kernel::{sha256, sha256_hex};
use symbiote_runtime::{ClockPort, TempIdPort, encode_babl_signal_record};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int};

use crate::babl_f::{
    BABLF_BACKTEST_PRODUCER_ID, LockedBablSignalLog, LockedSignalLogOps, ProducerHeads,
    load_babl_f_signal_log_file, next_producer_event_id,
};
use crate::error::{RunnerError, check_optional_interrupt};
use crate::review::SignalLogPath;
use crate::types::{OutputFormat, PlanPath};
use crate::watch::{
    CommonGitDir, WatchRepoPath, WatchScratchDir, default_scratch_dir_under,
    default_signal_log_path, resolve_common_git_dir_with_interrupt, run_git_command_with_program,
    run_git_command_with_program_with_interrupt, run_git_output_with_program,
};

/// Subdirectory name under the system temporary directory holding per-repository `sym babl-f backtest` scratch roots.
pub const BACKTEST_SCRATCH_ROOT_DIR_NAME: &str = "symbiote-backtest";

/// Prefix for scratch detached and draft worktree directories created under `scratch_dir`.
pub const BACKTEST_WORKTREE_PREFIX: &str = "symbiote-backtest-wt-";

/// Prefix for isolated `CARGO_TARGET_DIR` directories created under `scratch_dir`.
pub const BACKTEST_TARGET_PREFIX: &str = "symbiote-backtest-target-";

/// Prefix for run-unique staged YAML rule directories created under `scratch_dir`.
pub const BACKTEST_RULE_STAGE_PREFIX: &str = "symbiote-backtest-rule-";

/// Default local repository path evaluated by `sym babl-f backtest` (`"."`).
pub const DEFAULT_BACKTEST_REPO: &str = ".";

/// Default `dag-chart` plan path targeted by `BurndownMode::QueuePlanTask` (`"plan.yaml"`).
pub const DEFAULT_BACKTEST_PLAN_FILE: &str = "plan.yaml";

/// Rule identifier stamped on generated inline `ast-grep` pattern rules.
pub const BACKTEST_INLINE_PATTERN_RULE_ID: &str = "symbiote-backtest-inline-pattern";

verin::verus! {
    /// Default per-command timeout in seconds for `sym babl-f backtest` (`300`).
    pub const DEFAULT_BACKTEST_TIMEOUT_SECS: u16 = 300;

    /// Maximum byte length of a [`RuleId`] (`128`, matching `symbiote_babl::RuleId`).
    pub const MAX_BACKTEST_RULE_ID_BYTES: usize = 128;

    /// Maximum byte length of a `dag-chart` `TaskId` (`128`, matching `symbiote_plan::TaskId`).
    pub const MAX_BURNDOWN_TASK_ID_BYTES: usize = 128;

    /// Fixed length in ASCII hexadecimal characters of the short SHA-256 digest suffix (`16`, 64 bits).
    pub const BACKTEST_SHORT_DIGEST_HEX_LEN: usize = 16;

    /// Maximum byte length of the readable candidate slug inside a derived [`RuleId`] (`64`).
    pub const BACKTEST_RULE_ID_SLUG_MAX_LEN: usize = 64;

    /// Maximum byte length of the readable rule slug inside a derived burn-down task ID (`48`).
    pub const BURNDOWN_TASK_ID_SLUG_MAX_LEN: usize = 48;

    /// Maximum byte length of any [`CandidateDetectorKind`] wire string (`"generator_improvement"`, `21`).
    pub const MAX_DETECTOR_KIND_WIRE_BYTES: usize = 21;

    /// Byte length of the default backtest rule prefix (`"backtest"`, `8`).
    pub const DEFAULT_BACKTEST_RULE_PREFIX_BYTES: usize = 8;

    /// Byte length of the burn-down task ID prefix (`"T-BURNDOWN-"`, `11`).
    pub const BURNDOWN_TASK_ID_PREFIX_BYTES: usize = 11;

    /// Formal proof that [`DEFAULT_BACKTEST_TIMEOUT_SECS`] lies within `CliTimeoutSecs` (`1..=3_600`).
    pub(crate) proof fn lemma_backtest_default_timeout_in_bounds()
        ensures
            1 <= DEFAULT_BACKTEST_TIMEOUT_SECS && DEFAULT_BACKTEST_TIMEOUT_SECS <= 3_600,
    {
    }

    /// Formal proof that a default derived [`RuleId`] (`"<prefix>:<kind>:<slug>-<digest>"`)
    /// using the default `"backtest"` prefix always fits within [`MAX_BACKTEST_RULE_ID_BYTES`]
    /// (`1..=128`) for every [`CandidateDetectorKind`] and any non-empty slug up to
    /// [`BACKTEST_RULE_ID_SLUG_MAX_LEN`].
    pub(crate) proof fn lemma_default_rule_id_fits_bounds(kind_len: usize, slug_len: usize)
        requires
            1 <= kind_len && kind_len <= MAX_DETECTOR_KIND_WIRE_BYTES,
            1 <= slug_len && slug_len <= BACKTEST_RULE_ID_SLUG_MAX_LEN,
        ensures
            1 <= DEFAULT_BACKTEST_RULE_PREFIX_BYTES + 1 + kind_len + 1 + slug_len + 1
                + BACKTEST_SHORT_DIGEST_HEX_LEN,
            DEFAULT_BACKTEST_RULE_PREFIX_BYTES + 1 + kind_len + 1 + slug_len + 1
                + BACKTEST_SHORT_DIGEST_HEX_LEN <= MAX_BACKTEST_RULE_ID_BYTES,
    {
    }

    /// Formal proof that a derived burn-down task ID (`"T-BURNDOWN-<SLUG>-<DIGEST>"`)
    /// always fits within [`MAX_BURNDOWN_TASK_ID_BYTES`] (`1..=128`) for any non-empty
    /// slug up to [`BURNDOWN_TASK_ID_SLUG_MAX_LEN`].
    pub(crate) proof fn lemma_burndown_task_id_fits_bounds(slug_len: usize)
        requires
            1 <= slug_len && slug_len <= BURNDOWN_TASK_ID_SLUG_MAX_LEN,
        ensures
            1 <= BURNDOWN_TASK_ID_PREFIX_BYTES + slug_len + 1 + BACKTEST_SHORT_DIGEST_HEX_LEN,
            BURNDOWN_TASK_ID_PREFIX_BYTES + slug_len + 1 + BACKTEST_SHORT_DIGEST_HEX_LEN
                <= MAX_BURNDOWN_TASK_ID_BYTES,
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

    /// Closed three-state result of verifying whether `refs/heads/<draft_branch>` exists
    /// before starting a detached draft-branch burn-down worktree.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum DraftBranchRefAvailability {
        /// Local branch ref does not exist yet and may be created after commit.
        Available,
        /// Local branch ref already exists and must never be overwritten or deleted.
        AlreadyExists,
        /// Git failed to verify branch availability (signal or exit code >= 2).
        CheckFailed,
    }

    /// Closed two-state decision after sandboxed autofix succeeds in a detached worktree.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum DraftBranchCommitAction {
        /// Autofix changed zero files: create no branch and report `draft_branch: None`.
        SkipNoChanges,
        /// Autofix changed one or more files: stage, commit, then create the branch at `HEAD`.
        CommitAndCreateBranch,
    }

    /// Spec-level classification of `git show-ref --verify --quiet refs/heads/<branch>` exit status.
    ///
    /// - Exit `0` means the branch already exists ([`DraftBranchRefAvailability::AlreadyExists`]).
    /// - Exit `1` means the branch does not exist yet ([`DraftBranchRefAvailability::Available`]).
    /// - Any signal or exit code `>= 2` fails closed ([`DraftBranchRefAvailability::CheckFailed`]).
    pub open spec fn spec_classify_draft_branch_ref_check(
        exit: ProcessExit,
    ) -> DraftBranchRefAvailability {
        match exit {
            ProcessExit::Signaled => DraftBranchRefAvailability::CheckFailed,
            ProcessExit::Exited(code) => {
                if code.spec_value() == 0 {
                    DraftBranchRefAvailability::AlreadyExists
                } else if code.spec_value() == 1 {
                    DraftBranchRefAvailability::Available
                } else {
                    DraftBranchRefAvailability::CheckFailed
                }
            }
        }
    }

    /// Classify the [`ProcessExit`] of `git show-ref --verify --quiet refs/heads/<branch>`
    /// into [`DraftBranchRefAvailability`].
    #[must_use]
    pub const fn classify_draft_branch_ref_check(
        exit: ProcessExit,
    ) -> (out: DraftBranchRefAvailability)
        ensures
            out == spec_classify_draft_branch_ref_check(exit),
            exit.spec_is_success() <==> (out == DraftBranchRefAvailability::AlreadyExists),
            (out == DraftBranchRefAvailability::Available)
                <==> (exit matches ProcessExit::Exited(c) && c.spec_value() == 1),
            (exit == ProcessExit::Signaled) ==> (out == DraftBranchRefAvailability::CheckFailed),
    {
        match exit {
            ProcessExit::Signaled => DraftBranchRefAvailability::CheckFailed,
            ProcessExit::Exited(code) => {
                if code.as_u8() == 0 {
                    DraftBranchRefAvailability::AlreadyExists
                } else if code.as_u8() == 1 {
                    DraftBranchRefAvailability::Available
                } else {
                    DraftBranchRefAvailability::CheckFailed
                }
            }
        }
    }

    /// Spec decision for whether a detached autofix run should commit and create a draft branch.
    pub open spec fn spec_decide_draft_branch_commit(has_changes: bool) -> DraftBranchCommitAction {
        if has_changes {
            DraftBranchCommitAction::CommitAndCreateBranch
        } else {
            DraftBranchCommitAction::SkipNoChanges
        }
    }

    /// Decide whether a completed detached autofix run should stage, commit, and create the
    /// draft branch (`has_changes == true`) or skip branch creation (`has_changes == false`).
    #[must_use]
    pub const fn decide_draft_branch_commit(has_changes: bool) -> (out: DraftBranchCommitAction)
        ensures
            out == spec_decide_draft_branch_commit(has_changes),
            has_changes <==> (out == DraftBranchCommitAction::CommitAndCreateBranch),
            !has_changes <==> (out == DraftBranchCommitAction::SkipNoChanges),
    {
        if has_changes {
            DraftBranchCommitAction::CommitAndCreateBranch
        } else {
            DraftBranchCommitAction::SkipNoChanges
        }
    }

    /// Formal proof that a pre-existing branch (`exit == 0`), a signaled process, or any
    /// Git error (`exit >= 2`) never classifies as [`DraftBranchRefAvailability::Available`].
    pub(crate) proof fn lemma_existing_or_failed_ref_check_never_available(exit: ProcessExit)
        requires
            !(exit matches ProcessExit::Exited(c) && c.spec_value() == 1),
        ensures
            spec_classify_draft_branch_ref_check(exit) != DraftBranchRefAvailability::Available,
    {
    }

    /// Formal proof that zero changed files never authorizes creating a draft branch.
    pub(crate) proof fn lemma_no_changes_never_creates_draft_branch()
        ensures
            spec_decide_draft_branch_commit(false) == DraftBranchCommitAction::SkipNoChanges,
    {
    }

    /// Spec default [`AutofixToolKind`] paired with a [`CandidateDetectorKind`].
    ///
    /// Only [`CandidateDetectorKind::ClippyConfig`] (`ClippyFix`) and
    /// [`CandidateDetectorKind::AstGrepRule`] (`AstGrepRewrite`) have an
    /// automated rewrite tool; [`CandidateDetectorKind::XtaskVerifyCheck`] and
    /// [`CandidateDetectorKind::GeneratorImprovement`] have none.
    pub open spec fn spec_default_autofix_tool_for(
        kind: CandidateDetectorKind,
    ) -> Option<AutofixToolKind> {
        match kind {
            CandidateDetectorKind::ClippyConfig => Some(AutofixToolKind::ClippyFix),
            CandidateDetectorKind::AstGrepRule => Some(AutofixToolKind::AstGrepRewrite),
            CandidateDetectorKind::XtaskVerifyCheck
            | CandidateDetectorKind::GeneratorImprovement => None,
        }
    }

    /// Spec compatibility predicate over `(CandidateDetectorKind, AutofixToolKind)` pairs.
    ///
    /// Permits strictly `(ClippyConfig, ClippyFix)` and `(AstGrepRule, AstGrepRewrite)`.
    pub open spec fn spec_autofix_tool_fits_detector(
        kind: CandidateDetectorKind,
        tool: AutofixToolKind,
    ) -> bool {
        matches!(
            (kind, tool),
            (CandidateDetectorKind::ClippyConfig, AutofixToolKind::ClippyFix)
                | (CandidateDetectorKind::AstGrepRule, AutofixToolKind::AstGrepRewrite)
        )
    }

    /// Spec resolution of the [`AutofixToolKind`] for a draft burn-down given `kind`
    /// and optional explicit `requested` tool override.
    pub open spec fn spec_resolve_autofix_tool(
        kind: CandidateDetectorKind,
        requested: Option<AutofixToolKind>,
    ) -> Option<AutofixToolKind> {
        match requested {
            None => spec_default_autofix_tool_for(kind),
            Some(tool) => {
                if spec_autofix_tool_fits_detector(kind, tool) {
                    Some(tool)
                } else {
                    None
                }
            }
        }
    }

    /// Return the default [`AutofixToolKind`] paired with `kind`, or `None` when
    /// `kind` has no fitting automated rewrite tool.
    #[must_use]
    pub const fn default_autofix_tool_for(
        kind: CandidateDetectorKind,
    ) -> (out: Option<AutofixToolKind>)
        ensures
            out == spec_default_autofix_tool_for(kind),
            (kind == CandidateDetectorKind::ClippyConfig)
                <==> (out == Some(AutofixToolKind::ClippyFix)),
            (kind == CandidateDetectorKind::AstGrepRule)
                <==> (out == Some(AutofixToolKind::AstGrepRewrite)),
            (kind == CandidateDetectorKind::XtaskVerifyCheck
                || kind == CandidateDetectorKind::GeneratorImprovement)
                <==> (out is None),
    {
        match kind {
            CandidateDetectorKind::ClippyConfig => Some(AutofixToolKind::ClippyFix),
            CandidateDetectorKind::AstGrepRule => Some(AutofixToolKind::AstGrepRewrite),
            CandidateDetectorKind::XtaskVerifyCheck
            | CandidateDetectorKind::GeneratorImprovement => None,
        }
    }

    /// Return `true` iff `tool` is a valid autofix mechanism for `kind`.
    #[must_use]
    pub const fn autofix_tool_fits_detector(
        kind: CandidateDetectorKind,
        tool: AutofixToolKind,
    ) -> (out: bool)
        ensures
            out == spec_autofix_tool_fits_detector(kind, tool),
            out <==> (spec_default_autofix_tool_for(kind) == Some(tool)),
    {
        matches!(
            (kind, tool),
            (CandidateDetectorKind::ClippyConfig, AutofixToolKind::ClippyFix)
                | (CandidateDetectorKind::AstGrepRule, AutofixToolKind::AstGrepRewrite)
        )
    }

    /// Resolve the fitting [`AutofixToolKind`] for `kind` and optional `requested` override,
    /// returning `None` fail-closed when `kind` has no fitting autofix or `requested`
    /// does not match `kind`.
    #[must_use]
    pub const fn resolve_autofix_tool(
        kind: CandidateDetectorKind,
        requested: Option<AutofixToolKind>,
    ) -> (out: Option<AutofixToolKind>)
        ensures
            out == spec_resolve_autofix_tool(kind, requested),
            out matches Some(tool) ==> spec_autofix_tool_fits_detector(kind, tool),
            (kind == CandidateDetectorKind::XtaskVerifyCheck
                || kind == CandidateDetectorKind::GeneratorImprovement)
                ==> (out is None),
            requested matches Some(tool) ==> (
                if spec_autofix_tool_fits_detector(kind, tool) {
                    out == Some(tool)
                } else {
                    out is None
                }
            ),
            (requested is None) ==> (out == spec_default_autofix_tool_for(kind)),
    {
        match requested {
            None => default_autofix_tool_for(kind),
            Some(tool) => {
                if autofix_tool_fits_detector(kind, tool) {
                    Some(tool)
                } else {
                    None
                }
            }
        }
    }

    /// Formal proof that `XtaskVerifyCheck` and `GeneratorImprovement` detectors never
    /// resolve to any [`AutofixToolKind`], even when an explicit `--autofix-tool` is supplied.
    pub(crate) proof fn lemma_non_autofixable_detectors_never_resolve_autofix(
        kind: CandidateDetectorKind,
        requested: Option<AutofixToolKind>,
    )
        requires
            kind == CandidateDetectorKind::XtaskVerifyCheck
                || kind == CandidateDetectorKind::GeneratorImprovement,
        ensures
            spec_resolve_autofix_tool(kind, requested) is None,
    {
    }

    /// Formal proof that any resolved [`AutofixToolKind`] fits its [`CandidateDetectorKind`].
    pub(crate) proof fn lemma_resolved_autofix_tool_always_fits_detector(
        kind: CandidateDetectorKind,
        requested: Option<AutofixToolKind>,
    )
        ensures
            spec_resolve_autofix_tool(kind, requested) matches Some(tool)
                ==> spec_autofix_tool_fits_detector(kind, tool),
    {
    }

    /// Closed two-state classification of whether a backtest candidate requires a
    /// regular YAML rule file staged into the run's isolated scratch directory.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum CandidateRuleFileRequirement {
        /// Inline or non-YAML-rule candidate (no run-local rule staging required).
        InlineOrNonRuleFile,
        /// `AstGrepRule` YAML rule file (`.yml`/`.yaml`) that must resolve to a regular
        /// file relative to `--repo` and be staged into a run-unique scratch directory.
        RequiredYamlRuleFile,
    }

    /// Closed three-state filesystem validation outcome for a candidate path resolved
    /// strictly relative to `--repo`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum RuleFileTargetValidity {
        /// Resolved path points to an existing regular file.
        RegularFile,
        /// Resolved path does not exist (including broken symlinks).
        Missing,
        /// Resolved path exists but is not a regular file (for example, a directory).
        NotRegularFile,
    }

    /// Closed five-state upfront resolution decision for a candidate path against `--repo`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum RuleFileResolution {
        /// Required YAML rule file is a regular file: read once and stage into scratch dir.
        StageRequiredYamlFile,
        /// Non-required candidate happens to point at a regular file: read bytes only.
        ReadOptionalFile,
        /// Inline or non-file candidate with no regular file on disk.
        TreatAsInline,
        /// Required YAML rule file does not exist (or is a broken symlink): fail closed.
        RejectMissing,
        /// Required YAML rule file exists but is not a regular file: fail closed.
        RejectNotRegularFile,
    }

    /// Spec classification of whether `(kind, is_yaml_path)` requires a regular YAML rule file.
    pub open spec fn spec_candidate_rule_file_requirement(
        kind: CandidateDetectorKind,
        is_yaml_path: bool,
    ) -> CandidateRuleFileRequirement {
        if kind == CandidateDetectorKind::AstGrepRule && is_yaml_path {
            CandidateRuleFileRequirement::RequiredYamlRuleFile
        } else {
            CandidateRuleFileRequirement::InlineOrNonRuleFile
        }
    }

    /// Classify whether `(kind, is_yaml_path)` requires a regular YAML rule file staged
    /// into the run's isolated scratch directory.
    #[must_use]
    pub const fn candidate_rule_file_requirement(
        kind: CandidateDetectorKind,
        is_yaml_path: bool,
    ) -> (out: CandidateRuleFileRequirement)
        ensures
            out == spec_candidate_rule_file_requirement(kind, is_yaml_path),
            (out == CandidateRuleFileRequirement::RequiredYamlRuleFile)
                <==> (kind == CandidateDetectorKind::AstGrepRule && is_yaml_path),
    {
        if matches!(kind, CandidateDetectorKind::AstGrepRule) && is_yaml_path {
            CandidateRuleFileRequirement::RequiredYamlRuleFile
        } else {
            CandidateRuleFileRequirement::InlineOrNonRuleFile
        }
    }

    /// Spec classification of filesystem metadata into [`RuleFileTargetValidity`].
    pub open spec fn spec_classify_rule_file_target(
        exists: bool,
        is_regular_file: bool,
    ) -> RuleFileTargetValidity {
        if !exists {
            RuleFileTargetValidity::Missing
        } else if is_regular_file {
            RuleFileTargetValidity::RegularFile
        } else {
            RuleFileTargetValidity::NotRegularFile
        }
    }

    /// Classify filesystem metadata probes `(exists, is_regular_file)` into
    /// [`RuleFileTargetValidity`].
    #[must_use]
    pub const fn classify_rule_file_target(
        exists: bool,
        is_regular_file: bool,
    ) -> (out: RuleFileTargetValidity)
        ensures
            out == spec_classify_rule_file_target(exists, is_regular_file),
            (out == RuleFileTargetValidity::RegularFile) <==> (exists && is_regular_file),
            (out == RuleFileTargetValidity::Missing) <==> !exists,
            (out == RuleFileTargetValidity::NotRegularFile) <==> (exists && !is_regular_file),
    {
        if !exists {
            RuleFileTargetValidity::Missing
        } else if is_regular_file {
            RuleFileTargetValidity::RegularFile
        } else {
            RuleFileTargetValidity::NotRegularFile
        }
    }

    /// Spec decision combining [`CandidateRuleFileRequirement`] and
    /// [`RuleFileTargetValidity`] into a closed [`RuleFileResolution`].
    pub open spec fn spec_decide_rule_file_resolution(
        req: CandidateRuleFileRequirement,
        validity: RuleFileTargetValidity,
    ) -> RuleFileResolution {
        match (req, validity) {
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
        }
    }

    /// Decide the upfront fail-closed [`RuleFileResolution`] from `req` and `validity`.
    #[must_use]
    pub const fn decide_rule_file_resolution(
        req: CandidateRuleFileRequirement,
        validity: RuleFileTargetValidity,
    ) -> (out: RuleFileResolution)
        ensures
            out == spec_decide_rule_file_resolution(req, validity),
            (out == RuleFileResolution::StageRequiredYamlFile)
                <==> (req == CandidateRuleFileRequirement::RequiredYamlRuleFile
                    && validity == RuleFileTargetValidity::RegularFile),
            (out == RuleFileResolution::ReadOptionalFile)
                <==> (req == CandidateRuleFileRequirement::InlineOrNonRuleFile
                    && validity == RuleFileTargetValidity::RegularFile),
            (out == RuleFileResolution::TreatAsInline)
                <==> (req == CandidateRuleFileRequirement::InlineOrNonRuleFile
                    && validity != RuleFileTargetValidity::RegularFile),
            (out == RuleFileResolution::RejectMissing)
                <==> (req == CandidateRuleFileRequirement::RequiredYamlRuleFile
                    && validity == RuleFileTargetValidity::Missing),
            (out == RuleFileResolution::RejectNotRegularFile)
                <==> (req == CandidateRuleFileRequirement::RequiredYamlRuleFile
                    && validity == RuleFileTargetValidity::NotRegularFile),
    {
        match (req, validity) {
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
        }
    }

    /// Formal proof that a required YAML rule file whose target is missing or not a regular
    /// file is always rejected and never staged or treated as inline.
    pub(crate) proof fn lemma_required_yaml_rule_rejects_missing_or_non_file(
        validity: RuleFileTargetValidity,
    )
        requires
            validity != RuleFileTargetValidity::RegularFile,
        ensures
            spec_decide_rule_file_resolution(
                CandidateRuleFileRequirement::RequiredYamlRuleFile,
                validity,
            ) == RuleFileResolution::RejectMissing
                || spec_decide_rule_file_resolution(
                    CandidateRuleFileRequirement::RequiredYamlRuleFile,
                    validity,
                ) == RuleFileResolution::RejectNotRegularFile,
    {
    }

    /// Formal proof that non-`AstGrepRule` detectors never require YAML rule staging or
    /// fail closed as missing/non-regular rule files.
    pub(crate) proof fn lemma_non_ast_grep_never_stages_or_rejects_rule_file(
        kind: CandidateDetectorKind,
        is_yaml_path: bool,
        validity: RuleFileTargetValidity,
    )
        requires
            kind != CandidateDetectorKind::AstGrepRule,
        ensures
            spec_decide_rule_file_resolution(
                spec_candidate_rule_file_requirement(kind, is_yaml_path),
                validity,
            ) == RuleFileResolution::ReadOptionalFile
                || spec_decide_rule_file_resolution(
                    spec_candidate_rule_file_requirement(kind, is_yaml_path),
                    validity,
                ) == RuleFileResolution::TreatAsInline,
    {
    }

    /// Closed three-state remediation classification explaining why a burn-down rule
    /// failed [`BurndownGateStatus::UnratifiedRule`] and which CLI step comes next.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum UnratifiedRuleGuidance {
        /// No proposal for `rule_id` is recorded yet: run `sym babl-f propose --record` first.
        ProposeFirst,
        /// A non-terminal proposal (`Proposed` or `Contested`) is open: accept it with `sym babl-f decide`.
        DecideExistingProposal,
        /// The latest proposal reached a terminal status (`Rejected` or `Superseded`): run a clean backtest and `sym babl-f propose --record`.
        ReproposeAfterTerminal,
    }

    /// Spec classification of remediation guidance for an unratified rule given the
    /// latest recorded proposal's effective [`ClaimStatus`].
    pub open spec fn spec_classify_unratified_rule_guidance(
        latest_proposal_status: Option<ClaimStatus>,
    ) -> UnratifiedRuleGuidance {
        match latest_proposal_status {
            None => UnratifiedRuleGuidance::ProposeFirst,
            Some(status) => {
                if status.spec_is_terminal() {
                    UnratifiedRuleGuidance::ReproposeAfterTerminal
                } else {
                    UnratifiedRuleGuidance::DecideExistingProposal
                }
            }
        }
    }

    /// Classify remediation guidance for an unratified rule from its latest recorded
    /// proposal's effective [`ClaimStatus`].
    #[must_use]
    pub const fn classify_unratified_rule_guidance(
        latest_proposal_status: Option<ClaimStatus>,
    ) -> (out: UnratifiedRuleGuidance)
        ensures
            out == spec_classify_unratified_rule_guidance(latest_proposal_status),
            (latest_proposal_status is None) <==> (out == UnratifiedRuleGuidance::ProposeFirst),
            (latest_proposal_status matches Some(s) && s.spec_is_terminal())
                <==> (out == UnratifiedRuleGuidance::ReproposeAfterTerminal),
            (latest_proposal_status matches Some(s) && !s.spec_is_terminal())
                <==> (out == UnratifiedRuleGuidance::DecideExistingProposal),
    {
        match latest_proposal_status {
            None => UnratifiedRuleGuidance::ProposeFirst,
            Some(status) => {
                if status.is_terminal() {
                    UnratifiedRuleGuidance::ReproposeAfterTerminal
                } else {
                    UnratifiedRuleGuidance::DecideExistingProposal
                }
            }
        }
    }

    /// Formal proof that unratified-rule guidance partitions `None`, non-terminal, and
    /// terminal proposal states completely for every non-`Accepted` rule status.
    pub(crate) proof fn lemma_unratified_rule_guidance_partition(
        latest_proposal_status: Option<ClaimStatus>,
    )
        requires
            latest_proposal_status != Some(ClaimStatus::Accepted),
        ensures
            (latest_proposal_status is None)
                <==> (spec_classify_unratified_rule_guidance(latest_proposal_status)
                    == UnratifiedRuleGuidance::ProposeFirst),
            (latest_proposal_status matches Some(s) && s.spec_is_terminal())
                <==> (spec_classify_unratified_rule_guidance(latest_proposal_status)
                    == UnratifiedRuleGuidance::ReproposeAfterTerminal),
            (latest_proposal_status matches Some(s) && !s.spec_is_terminal())
                <==> (spec_classify_unratified_rule_guidance(latest_proposal_status)
                    == UnratifiedRuleGuidance::DecideExistingProposal),
    {
    }
}

/// Closed four-state classification comparing a ratified [`RuleId`] in the signal
/// log against the current backtest candidate's detector kind, specification, and
/// on-disk rule-file content.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RatifiedCandidateCheck {
    /// The ratified rule cryptographically matches the current candidate's kind,
    /// specification, and rule-file content.
    #[verin(wire = "verified")]
    Verified,
    /// An explicit custom `--rule-id` was accepted in the signal log without any
    /// recorded candidate digest or contradicting detector kind to compare against.
    #[verin(wire = "unverified_explicit_rule_id")]
    UnverifiedExplicitRuleId,
    /// The rule was accepted under a legacy unhashed default rule ID lacking a
    /// candidate digest and requires a new decision by a person.
    #[verin(wire = "legacy_unhashed_rule_id")]
    LegacyUnhashedRuleId,
    /// The ratified rule or its pre-ratification backtest evidence belongs to a
    /// different detector kind, candidate specification, or rule-file content.
    #[verin(wire = "candidate_mismatch")]
    CandidateMismatch,
}

verin::verus! {
    impl RatifiedCandidateCheck {
        /// Spec predicate identifying checks that permit burn-down execution.
        pub open spec fn spec_permits_burndown(self) -> bool {
            matches!(self, Self::Verified | Self::UnverifiedExplicitRuleId)
        }

        /// Spec predicate identifying checks where candidate identity matched
        /// cryptographically against the ratified rule.
        pub open spec fn spec_is_candidate_verified(self) -> bool {
            matches!(self, Self::Verified)
        }

        /// Return `true` iff this candidate check permits burn-down to proceed.
        #[must_use]
        pub const fn permits_burndown(self) -> (res: bool)
            ensures
                res == self.spec_permits_burndown(),
                (self == Self::LegacyUnhashedRuleId || self == Self::CandidateMismatch) ==> !res,
        {
            matches!(self, Self::Verified | Self::UnverifiedExplicitRuleId)
        }

        /// Return `true` iff the current candidate's kind, specification, and
        /// rule-file content matched the ratified rule cryptographically.
        #[must_use]
        pub const fn is_candidate_verified(self) -> (res: bool)
            ensures
                res == self.spec_is_candidate_verified(),
                res ==> self.spec_permits_burndown(),
        {
            matches!(self, Self::Verified)
        }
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
    /// Candidate-identity verification status for permitted burn-down (`None` when disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_check: Option<RatifiedCandidateCheck>,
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

fn yaml_value_is_ast_grep_fix(val: &yaml_rust2::Yaml) -> bool {
    match val {
        yaml_rust2::Yaml::String(_) => true,
        yaml_rust2::Yaml::Hash(fix_map) => matches!(
            fix_map.get(&yaml_rust2::Yaml::String("template".to_owned())),
            Some(yaml_rust2::Yaml::String(_))
        ),
        _ => false,
    }
}

/// Return `true` iff `rule_file_bytes` is valid UTF-8 YAML containing at least
/// one rule mapping document and every document defines an `ast-grep` `fix`
/// rewrite (a template string or a mapping with a string `template`).
#[must_use]
pub fn ast_grep_rule_yaml_has_fix(rule_file_bytes: &[u8]) -> bool {
    let Ok(text) = core::str::from_utf8(rule_file_bytes) else {
        return false;
    };
    let Ok(docs) = yaml_rust2::YamlLoader::load_from_str(text) else {
        return false;
    };
    !docs.is_empty()
        && docs.iter().all(|doc| {
            doc.as_hash().is_some_and(|map| {
                map.get(&yaml_rust2::Yaml::String("fix".to_owned()))
                    .is_some_and(yaml_value_is_ast_grep_fix)
            })
        })
}

/// Validate and resolve the fitting [`AutofixToolKind`] for `DraftBranch` burn-down,
/// failing closed when `detector_kind` has no fitting autofix, `requested` does not fit
/// `detector_kind`, or an `AstGrepRule` candidate is not a YAML rule file defining a
/// `fix` rewrite.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when no fitting autofix exists for the candidate.
pub fn resolve_draft_autofix_tool(
    detector_kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    requested: Option<AutofixToolKind>,
    rule_file_bytes: Option<&[u8]>,
) -> Result<AutofixToolKind, RunnerError> {
    let tool = resolve_autofix_tool(detector_kind, requested).ok_or_else(|| match requested {
        Some(req) => backtest_err(
            "autofix_tool",
            format!(
                "sandboxed draft burn-down refused: autofix tool `{}` does not fit `{}` detector",
                req.as_str(),
                detector_kind.as_str(),
            ),
        ),
        None => backtest_err(
            "autofix_tool",
            format!(
                "sandboxed draft burn-down refused: `{}` detector has no fitting autofix tool",
                detector_kind.as_str(),
            ),
        ),
    })?;

    if tool == AutofixToolKind::AstGrepRewrite {
        if !is_yaml_rule_path(candidate.as_str()) {
            return Err(backtest_err(
                "autofix_tool",
                format!(
                    "sandboxed draft burn-down refused: inline ast-grep pattern `{}` has no rewrite; supply a YAML rule file with a `fix` rewrite",
                    candidate.as_str(),
                ),
            ));
        }
        if rule_file_bytes.is_none_or(|bytes| !ast_grep_rule_yaml_has_fix(bytes)) {
            return Err(backtest_err(
                "autofix_tool",
                format!(
                    "sandboxed draft burn-down refused: ast-grep rule file `{}` does not define a `fix` rewrite",
                    candidate.as_str(),
                ),
            ));
        }
    }

    Ok(tool)
}

const CANDIDATE_DIGEST_DOMAIN: &[u8] = b"symbiote-backtest-candidate-v1\0";
const BURNDOWN_TASK_DIGEST_DOMAIN: &[u8] = b"symbiote-burndown-task-v1\0";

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

/// Compute the 16-character lowercase hexadecimal SHA-256 short digest identifying
/// `(kind, candidate, rule_file_bytes)` injectively.
#[must_use]
pub fn candidate_short_digest_hex(
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    rule_file_bytes: Option<&[u8]>,
) -> String {
    let kind_bytes = kind.as_str().as_bytes();
    let spec_bytes = candidate.as_str().as_bytes();
    let mut preimage = Vec::new();
    preimage.extend_from_slice(CANDIDATE_DIGEST_DOMAIN);
    preimage.extend_from_slice(&(kind_bytes.len() as u64).to_be_bytes());
    preimage.extend_from_slice(kind_bytes);
    preimage.extend_from_slice(&(spec_bytes.len() as u64).to_be_bytes());
    preimage.extend_from_slice(spec_bytes);
    match rule_file_bytes {
        None => preimage.push(0),
        Some(bytes) => {
            preimage.push(1);
            preimage.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            preimage.extend_from_slice(bytes);
        }
    }
    let hex = sha256_hex(&preimage);
    hex[..BACKTEST_SHORT_DIGEST_HEX_LEN].to_owned()
}

/// Validated candidate source content resolved once strictly against `--repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedCandidateContent {
    /// Required `AstGrepRule` YAML rule file verified as a regular file, with exact bytes
    /// captured once for rule-ID hashing, run-local staging, autofix validation, and footprint.
    RequiredRuleFile(Vec<u8>),
    /// Optional regular-file bytes for a non-YAML or non-`AstGrepRule` candidate.
    OptionalFile(Vec<u8>),
    /// Inline specification with no backing regular file on disk.
    Inline,
}

impl ResolvedCandidateContent {
    /// Return the captured bytes when backed by a regular file on disk.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::RequiredRuleFile(bytes) | Self::OptionalFile(bytes) => Some(bytes.as_slice()),
            Self::Inline => None,
        }
    }

    /// Return the captured bytes strictly when this candidate requires run-local
    /// rule-file staging (`AstGrepRule` YAML rule file).
    #[must_use]
    pub fn required_rule_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::RequiredRuleFile(bytes) => Some(bytes.as_slice()),
            Self::OptionalFile(_) | Self::Inline => None,
        }
    }

    /// Consume `self` and return the captured file bytes, if any.
    #[must_use]
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::RequiredRuleFile(bytes) | Self::OptionalFile(bytes) => Some(bytes),
            Self::Inline => None,
        }
    }
}

/// Run-unique staged copy of a required YAML rule file inside `scratch_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRuleFile {
    /// Run-unique directory holding the staged rule file (removed unconditionally on exit).
    pub stage_dir: PathBuf,
    /// Absolute path to the staged YAML rule file inside `stage_dir`.
    pub rule_path: PathBuf,
    /// Validated [`CandidateSpec`] wrapping `rule_path` for `ast-grep scan --rule`.
    pub rule_spec: CandidateSpec,
}

/// Resolve and read candidate content once strictly against `repo_path`.
///
/// Relative paths resolve strictly against `repo_path` (`Path::join` preserves
/// absolute paths without ever falling back to the process working directory).
/// When `kind` is [`CandidateDetectorKind::AstGrepRule`] and `candidate` names a YAML
/// rule file (`.yml` or `.yaml`), fails closed with [`RunnerError::InvalidConfig`]
/// before any worktree or branch is created if the resolved path does not exist
/// (including broken symlinks) or is not a regular file (for example, a directory).
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when a required YAML rule file is missing
/// or not a regular file, or [`RunnerError::Io`] if reading an existing regular file fails.
pub fn resolve_candidate_content(
    repo_path: &WatchRepoPath,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
) -> Result<ResolvedCandidateContent, RunnerError> {
    let candidate_path = Path::new(repo_path.as_str()).join(candidate.as_str());
    let req = candidate_rule_file_requirement(kind, is_yaml_rule_path(candidate.as_str()));
    let validity = match fs::metadata(&candidate_path) {
        Ok(meta) => classify_rule_file_target(true, meta.is_file()),
        Err(_) => classify_rule_file_target(false, false),
    };
    let resolution = decide_rule_file_resolution(req, validity);
    match resolution {
        RuleFileResolution::RejectMissing => Err(backtest_err(
            "candidate",
            format!(
                "ast-grep rule file `{}` does not exist at `{}`",
                candidate.as_str(),
                candidate_path.display(),
            ),
        )),
        RuleFileResolution::RejectNotRegularFile => Err(backtest_err(
            "candidate",
            format!(
                "ast-grep rule file `{}` at `{}` is not a regular file",
                candidate.as_str(),
                candidate_path.display(),
            ),
        )),
        RuleFileResolution::TreatAsInline => Ok(ResolvedCandidateContent::Inline),
        RuleFileResolution::StageRequiredYamlFile | RuleFileResolution::ReadOptionalFile => {
            let bytes = fs::read(&candidate_path).map_err(|err| RunnerError::Io {
                operation: "read candidate rule file",
                detail: err.to_string(),
            })?;
            Ok(if matches!(resolution, RuleFileResolution::StageRequiredYamlFile) {
                ResolvedCandidateContent::RequiredRuleFile(bytes)
            } else {
                ResolvedCandidateContent::OptionalFile(bytes)
            })
        }
    }
}

/// Read on-disk rule-file content bytes for candidate identity hashing.
///
/// Resolves `candidate` strictly against `repo_path` (`Path::join` preserves
/// absolute paths without ever falling back to the process working directory).
/// When `kind` is [`CandidateDetectorKind::AstGrepRule`] and `candidate` names a YAML
/// rule file (`.yml` or `.yaml`), fails closed with [`RunnerError::InvalidConfig`]
/// if the path is missing or is not a regular file. When `candidate` names any
/// existing regular file, reads its bytes; otherwise returns `Ok(None)`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when a required YAML rule file is missing
/// or not a regular file, or [`RunnerError::Io`] when an existing regular file
/// cannot be read.
pub fn read_candidate_rule_file_bytes(
    repo_path: &WatchRepoPath,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
) -> Result<Option<Vec<u8>>, RunnerError> {
    resolve_candidate_content(repo_path, kind, candidate).map(ResolvedCandidateContent::into_bytes)
}

/// Derive a deterministic default [`RuleId`] from `prefix`, `kind`, `candidate`,
/// and optional on-disk `rule_file_bytes` by pairing a readable slug with a
/// 16-character SHA-256 short digest.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the derived rule identifier violates bounds.
pub fn derive_default_rule_id_with_content(
    prefix: &str,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    rule_file_bytes: Option<&[u8]>,
) -> Result<RuleId, RunnerError> {
    let slug = slugify_ascii_token(candidate.as_str(), BACKTEST_RULE_ID_SLUG_MAX_LEN);
    let digest = candidate_short_digest_hex(kind, candidate, rule_file_bytes);
    parse_backtest_rule_id(format!("{prefix}:{}:{slug}-{digest}", kind.as_str()))
}

/// Derive a deterministic default [`RuleId`] from `prefix`, `kind`, and inline
/// `candidate` by pairing a readable slug with a 16-character SHA-256 short digest.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the derived rule identifier violates bounds.
pub fn derive_default_rule_id_with_prefix(
    prefix: &str,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
) -> Result<RuleId, RunnerError> {
    derive_default_rule_id_with_content(prefix, kind, candidate, None)
}

fn slugify_rule_id_upper_arg(rule_id: &RuleId, max_len: usize) -> ShortCommandArg {
    let mut chars = Vec::with_capacity(max_len);
    let mut prev_dash = true;
    for ch in CommandArg::from_domain(rule_id).chars() {
        if chars.len() >= max_len {
            break;
        }
        if ch.as_char().is_ascii_alphanumeric() {
            chars.push(ch.to_ascii_uppercase());
            prev_dash = false;
        } else if !prev_dash {
            chars.push(CommandChar::const_new::<'-'>());
            prev_dash = true;
        }
    }
    while chars.last().is_some_and(|ch| ch.as_char() == '-') {
        let _ = chars.pop();
    }
    if chars.is_empty() {
        short_command_arg!("CANDIDATE")
    } else {
        ShortCommandArg::from_chars_capped(chars, max_len)
    }
}

fn derive_burndown_task_id_arg(rule_id: &RuleId) -> CommandArg {
    let slug = slugify_rule_id_upper_arg(rule_id, BURNDOWN_TASK_ID_SLUG_MAX_LEN);
    let mut preimage = Vec::new();
    preimage.extend_from_slice(BURNDOWN_TASK_DIGEST_DOMAIN);
    preimage.extend_from_slice(rule_id.as_str().as_bytes());
    let digest_bytes = sha256(&preimage);
    let hex_chars: Vec<CommandChar> = static_command_arg!("0123456789ABCDEF").chars().collect();
    let mut digest_chars = Vec::new();
    for &byte in &digest_bytes {
        digest_chars.push(hex_chars[usize::from(byte >> 4)]);
        digest_chars.push(hex_chars[usize::from(byte & 0x0f)]);
    }
    let digest = ShortCommandArg::from_chars_capped(digest_chars, BACKTEST_SHORT_DIGEST_HEX_LEN);
    CommandArg::concat_short([
        short_command_arg!("T-BURNDOWN-"),
        slug,
        short_command_arg!("-"),
        digest,
    ])
}

/// Derive a deterministic `dag-chart` burn-down task ID from `rule_id`, pairing
/// a readable uppercase prefix with a 16-character uppercase SHA-256 short digest
/// so distinct rules never collide after slugification or truncation.
#[must_use]
pub fn derive_burndown_task_id(rule_id: &RuleId) -> String {
    derive_burndown_task_id_arg(rule_id).into_inner()
}

fn is_short_hex_digest(token: &str) -> bool {
    token.len() == BACKTEST_SHORT_DIGEST_HEX_LEN
        && token.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn has_short_hex_digest_suffix(raw: &str) -> bool {
    raw.rsplit_once('-').is_some_and(|(_, suffix)| is_short_hex_digest(suffix))
}

fn extract_key_value_tokens<'a>(text: &'a str, key: &str) -> impl Iterator<Item = &'a str> {
    text.split_ascii_whitespace().filter_map(move |word| {
        word.strip_prefix(key)
            .map(|val| val.trim_end_matches(['.', ',', ';', ')']))
            .filter(|val| !val.is_empty())
    })
}

fn legacy_unhashed_rule_str(
    rule_prefix: &str,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
) -> String {
    format!("{rule_prefix}:{}:{}", kind.as_str(), slugify_ascii_token(candidate.as_str(), 80))
}

fn is_rule_str_accepted(log: &SignalLog, rule_str: &str) -> bool {
    let mut latest_proposal_id = None;
    for accepted in log.accepted() {
        if let SignalBody::Proposal(prop) = accepted.payload().body()
            && prop.rule_id().as_str() == rule_str
        {
            latest_proposal_id = Some(accepted.id());
        }
    }
    latest_proposal_id.and_then(|id| log.effective_status(id)) == Some(ClaimStatus::Accepted)
}

/// Verify whether a ratified [`RuleId`] in `log` matches the current candidate's
/// detector kind, specification, and optional on-disk rule-file content.
#[must_use]
pub fn verify_ratified_rule_candidate(
    log: &SignalLog,
    rule_prefix: &str,
    rule_id: &RuleId,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    rule_file_bytes: Option<&[u8]>,
) -> RatifiedCandidateCheck {
    let expected_digest = candidate_short_digest_hex(kind, candidate, rule_file_bytes);
    if derive_default_rule_id_with_content(rule_prefix, kind, candidate, rule_file_bytes)
        .is_ok_and(|derived| derived == *rule_id)
    {
        return RatifiedCandidateCheck::Verified;
    }

    if rule_id.as_str().strip_prefix(rule_prefix).is_some_and(|rest| rest.starts_with(':')) {
        return if has_short_hex_digest_suffix(rule_id.as_str()) {
            RatifiedCandidateCheck::CandidateMismatch
        } else {
            RatifiedCandidateCheck::LegacyUnhashedRuleId
        };
    }

    let mut latest_proposal: Option<(EventId, &ProposalPayload)> = None;
    for accepted in log.accepted() {
        if let SignalBody::Proposal(prop) = accepted.payload().body()
            && prop.rule_id() == rule_id
        {
            latest_proposal = Some((accepted.id(), prop));
        }
    }
    let Some((prop_id, prop)) = latest_proposal else {
        return RatifiedCandidateCheck::UnverifiedExplicitRuleId;
    };

    let mut cutoff_idx = log.accepted().len();
    for (idx, accepted) in log.accepted().iter().enumerate() {
        if let SignalBody::HumanRuling(ruling) = accepted.payload().body()
            && ruling.target_event == prop_id
        {
            cutoff_idx = idx;
        }
    }

    let mut matched_digest = false;
    let check_text = |text: &str, matched: &mut bool| -> bool {
        for recorded_kind in extract_key_value_tokens(text, "kind=") {
            if recorded_kind != kind.as_str() {
                return false;
            }
        }
        for recorded_digest in extract_key_value_tokens(text, "candidate_digest=") {
            if recorded_digest != expected_digest {
                return false;
            }
            *matched = true;
        }
        true
    };

    if !check_text(prop.summary().as_str(), &mut matched_digest)
        || !check_text(prop.rationale().as_str(), &mut matched_digest)
    {
        return RatifiedCandidateCheck::CandidateMismatch;
    }
    if matched_digest {
        return RatifiedCandidateCheck::Verified;
    }

    for accepted in &log.accepted()[..cutoff_idx] {
        if let SignalBody::Observation(obs) = accepted.payload().body()
            && let Some(ReproWitness::HistoricalBacktest { detector_rule, .. }) = &obs.witness
            && detector_rule == rule_id
            && !check_text(obs.summary.as_str(), &mut matched_digest)
        {
            return RatifiedCandidateCheck::CandidateMismatch;
        }
    }

    if matched_digest {
        RatifiedCandidateCheck::Verified
    } else {
        RatifiedCandidateCheck::UnverifiedExplicitRuleId
    }
}

/// Measure `(spec_lines, spec_bytes)` from pre-read rule-file bytes when present
/// and valid UTF-8, falling back to the inline `candidate` specification otherwise.
#[must_use]
pub fn measure_candidate_spec_footprint_from_bytes(
    candidate: &CandidateSpec,
    rule_file_bytes: Option<&[u8]>,
) -> (usize, usize) {
    if let Some(bytes) = rule_file_bytes
        && let Ok(content) = core::str::from_utf8(bytes)
    {
        return (content.lines().count().max(1), content.len());
    }
    (candidate.as_str().lines().count().max(1), candidate.as_str().len())
}

/// Measure `(spec_lines, spec_bytes)` of a candidate detector spec file or inline spec.
///
/// Resolves relative paths strictly against `repo_path` (`Path::join` preserves
/// absolute paths without ever falling back to the process working directory).
#[must_use]
pub fn measure_candidate_spec_footprint(
    repo_path: &WatchRepoPath,
    candidate: &CandidateSpec,
) -> (usize, usize) {
    let candidate_path = Path::new(repo_path.as_str()).join(candidate.as_str());
    let file_bytes = if candidate_path.is_file() { fs::read(&candidate_path).ok() } else { None };
    measure_candidate_spec_footprint_from_bytes(candidate, file_bytes.as_deref())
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

/// Build the single-document JSON [`CommandArg`] for `ast-grep scan --inline-rules`.
fn build_ast_grep_inline_pattern_rule_arg(pattern: &CandidateSpec) -> CommandArg {
    CommandArg::concat_short([
        short_command_arg!(r#"{"id":""#),
        short_command_arg!(BACKTEST_INLINE_PATTERN_RULE_ID),
        short_command_arg!(r#"","language":"Rust","rule":{"pattern":"#),
        ShortCommandArg::from_json_quoted_path_text(pattern),
        short_command_arg!(r#"},"severity":"error"}"#),
    ])
}

/// Build the single-document JSON `ast-grep scan --inline-rules` rule payload
/// for a validated inline Rust pattern [`CandidateSpec`].
///
/// Encoding the rule as JSON ensures that no pattern string (quotes, backslashes,
/// colons, `#`, `---`, or other YAML metacharacters) can inject extra YAML
/// documents or alter `id`, `language`, or `severity`, and guarantees the
/// argument starts with `{` rather than `-`.
#[must_use]
pub fn build_ast_grep_inline_pattern_rule(pattern: &CandidateSpec) -> String {
    build_ast_grep_inline_pattern_rule_arg(pattern).into_inner()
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
            CommandArgs::from_validated_array([
                static_command_arg!("clippy"),
                static_command_arg!("--workspace"),
                static_command_arg!("--all-targets"),
                static_command_arg!("--message-format=json"),
                static_command_arg!("--"),
                static_command_arg!("-D"),
                CommandArg::from(candidate),
            ]),
        ),
        CandidateDetectorKind::AstGrepRule => {
            let (rule_flag, rule_arg) = if is_yaml_rule_path(spec) {
                (static_command_arg!("--rule"), CommandArg::from(candidate))
            } else {
                (
                    static_command_arg!("--inline-rules"),
                    build_ast_grep_inline_pattern_rule_arg(candidate),
                )
            };
            (
                programs.ast_grep.clone(),
                CommandArgs::from_validated_array([
                    static_command_arg!("scan"),
                    rule_flag,
                    rule_arg,
                    static_command_arg!("--error"),
                    static_command_arg!("--json=stream"),
                    static_command_arg!("."),
                ]),
            )
        }
        CandidateDetectorKind::XtaskVerifyCheck => {
            if spec == "verify" {
                (
                    programs.cargo.clone(),
                    CommandArgs::from_validated_array([
                        static_command_arg!("xtask"),
                        static_command_arg!("verify"),
                    ]),
                )
            } else {
                (
                    programs.cargo.clone(),
                    CommandArgs::from_validated_array([
                        static_command_arg!("xtask"),
                        static_command_arg!("verify"),
                        static_command_arg!("--check"),
                        CommandArg::from(candidate),
                    ]),
                )
            }
        }
        CandidateDetectorKind::GeneratorImprovement => (
            programs.cargo.clone(),
            CommandArgs::from_validated_array([
                static_command_arg!("test"),
                static_command_arg!("--workspace"),
                CommandArg::from(candidate),
            ]),
        ),
    };
    CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir: Some(worktree_dir) }
}

/// Build the bounded [`CommandSpec`] for running sandboxed autofix `tool` in `worktree_dir`.
///
/// For [`AutofixToolKind::ClippyFix`], suppresses all other lints (`-A warnings`) and
/// enables only `candidate` (`--force-warn <lint>`) so unrelated default-on or workspace
/// lints are never rewritten under the ratified rule's draft commit.
///
/// For [`AutofixToolKind::AstGrepRewrite`], runs `ast-grep scan --rule <spec> --update-all .`
/// against a pre-validated YAML rule file defining a `fix` rewrite.
#[must_use]
pub fn autofix_command_spec(
    tool: AutofixToolKind,
    candidate: &CandidateSpec,
    worktree_dir: WorkingDir,
    programs: &BacktestPrograms,
) -> CommandSpec {
    let (program, args) = match tool {
        AutofixToolKind::ClippyFix => (
            programs.cargo.clone(),
            CommandArgs::from_validated_array([
                static_command_arg!("clippy"),
                static_command_arg!("--fix"),
                static_command_arg!("--allow-dirty"),
                static_command_arg!("--allow-staged"),
                static_command_arg!("--workspace"),
                static_command_arg!("--all-targets"),
                static_command_arg!("--"),
                static_command_arg!("-A"),
                static_command_arg!("warnings"),
                static_command_arg!("--force-warn"),
                CommandArg::from(candidate),
            ]),
        ),
        AutofixToolKind::AstGrepRewrite => (
            programs.ast_grep.clone(),
            CommandArgs::from_validated_array([
                static_command_arg!("scan"),
                static_command_arg!("--rule"),
                CommandArg::from(candidate),
                static_command_arg!("--update-all"),
                static_command_arg!("."),
            ]),
        ),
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
    interrupt: Option<&AtomicBool>,
) -> Result<PathBuf, RunnerError> {
    let raw = if let Some(dir) = &opts.scratch_dir {
        PathBuf::from(dir.as_str())
    } else {
        let temp_dir = temp_id.temp_dir();
        let derived = match common_git_dir {
            Some(common) => {
                default_scratch_dir_under(common, &temp_dir, BACKTEST_SCRATCH_ROOT_DIR_NAME)?
            }
            None => default_scratch_dir_under(
                &resolve_common_git_dir_with_interrupt(
                    runner,
                    &opts.repo_path,
                    opts.timeout_secs,
                    interrupt,
                )?,
                &temp_dir,
                BACKTEST_SCRATCH_ROOT_DIR_NAME,
            )?,
        };
        PathBuf::from(derived.as_str())
    };
    let resolved = crate::watch::resolve_absolute_scratch_dir(&raw)?;
    let path = PathBuf::from(resolved.as_str());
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
        vec![
            "worktree".to_owned(),
            "remove".to_owned(),
            "--force".to_owned(),
            "--force".to_owned(),
            wt_str,
        ],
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
    interrupt: Option<&AtomicBool>,
) -> Result<GitOid, RunnerError> {
    let rev = format!("{}~1^{{commit}}", fix_commit.as_str());
    let stdout = run_git_command_with_program_with_interrupt(
        runner,
        "git",
        repo_path,
        vec!["rev-parse".to_owned(), "--verify".to_owned(), rev],
        timeout,
        interrupt,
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
    interrupt: Option<&AtomicBool>,
) -> Result<(ProcessOutput, u64), RunnerError> {
    let env_policy = ChildEnvPolicy::minimal()
        .with_build_cache(SharedBuildCacheMode::SharedTargetDir(target_dir.clone()));
    let started = clock.now();
    let result = runner.run_with_env_policy(spec, &env_policy, Some(timeout), None, interrupt);
    let elapsed_ms = clock.now().saturating_duration_since(started);
    let output = match result
        .map_err(|err| RunnerError::Io {
            operation: "run backtest command",
            detail: format!("{err:?}"),
        })?
        .filter(|_| !interrupt.is_some_and(|flag| flag.load(Ordering::Acquire)))
    {
        Some(output) => output,
        None if interrupt.is_some_and(|flag| flag.load(Ordering::Acquire)) => {
            return Err(RunnerError::Interrupted);
        }
        None => {
            return Err(RunnerError::Io {
                operation: "run backtest command",
                detail: "command returned without captured output".to_owned(),
            });
        }
    };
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

/// Stage `rule_bytes` into a run-unique directory under `scratch_dir` using
/// injectable directory-creation and file-write operations.
///
/// Validates the staged path against [`CandidateSpec`] before touching the
/// filesystem, requires exclusive directory creation so concurrent backtests
/// never collide, and removes the newly created directory if writing fails.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the staged path violates
/// [`CandidateSpec`] bounds, or [`RunnerError::Io`] on directory creation or
/// file write failure.
pub fn prepare_staged_rule_file_with_io(
    scratch_dir: &Path,
    fix_commit: &GitOid,
    temp_id: &dyn TempIdPort,
    rule_bytes: &[u8],
    create_dir_fn: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    write_fn: &mut dyn FnMut(&Path, &[u8]) -> std::io::Result<()>,
) -> Result<StagedRuleFile, RunnerError> {
    let abs_scratch = crate::watch::resolve_absolute_scratch_dir(scratch_dir)?;
    let short_oid = &fix_commit.as_str()[..12];
    let stage_suffix = format!("{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let stage_dir =
        Path::new(abs_scratch.as_str()).join(format!("{BACKTEST_RULE_STAGE_PREFIX}{stage_suffix}"));
    let rule_path = stage_dir.join("rule.yml");
    let rule_spec = CandidateSpec::try_new(rule_path.to_string_lossy().into_owned())
        .map_err(|err| backtest_err("candidate", err.to_string()))?;
    create_dir_fn(&stage_dir).map_err(|err| RunnerError::Io {
        operation: "create staged rule directory",
        detail: err.to_string(),
    })?;
    if let Err(err) = write_fn(&rule_path, rule_bytes) {
        drop(fs::remove_dir_all(&stage_dir));
        return Err(RunnerError::Io {
            operation: "write staged rule file",
            detail: err.to_string(),
        });
    }
    Ok(StagedRuleFile { stage_dir, rule_path, rule_spec })
}

/// Allocate a run-unique directory under `scratch_dir` and write the exact
/// candidate rule bytes into it so old-commit and draft worktrees always execute
/// the exact candidate rule file without colliding across concurrent runs.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the staged path violates
/// [`CandidateSpec`] bounds, or [`RunnerError::Io`] if exclusive directory
/// creation or file writing fails.
pub fn prepare_staged_rule_file(
    scratch_dir: &Path,
    fix_commit: &GitOid,
    temp_id: &dyn TempIdPort,
    rule_bytes: &[u8],
) -> Result<StagedRuleFile, RunnerError> {
    prepare_staged_rule_file_with_io(
        scratch_dir,
        fix_commit,
        temp_id,
        rule_bytes,
        &mut |path| fs::create_dir(path),
        &mut |path, bytes| fs::write(path, bytes),
    )
}

fn reserve_scratch_worktree_dir(scratch_dir: &Path, wt_path: &Path) -> Result<(), RunnerError> {
    fs::create_dir_all(scratch_dir).map_err(|err| RunnerError::Io {
        operation: "create backtest scratch directory",
        detail: err.to_string(),
    })?;
    fs::create_dir(wt_path).map_err(|err| RunnerError::Io {
        operation: "reserve backtest scratch worktree directory",
        detail: err.to_string(),
    })
}

/// Pin a temporary detached worktree at `commit_oid`, run the candidate detector,
/// and remove the scratch worktree unconditionally.
///
/// Direct callers evaluating an `AstGrepRule` YAML rule file should pass the
/// pre-staged [`StagedRuleFile::rule_spec`] returned by [`prepare_staged_rule_file`]
/// so `ast-grep` executes the repository's candidate rule file inside old commits.
#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing detached worktree pin, detector execution, and guaranteed cleanup"
)]
fn evaluate_commit_in_detached_worktree_with_interrupt(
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
    interrupt: Option<&AtomicBool>,
) -> Result<(ProcessOutput, u64), RunnerError> {
    let short_oid = &commit_oid.as_str()[..12];
    let suffix = format!("{label}-{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let wt_path = scratch_dir.join(format!("{BACKTEST_WORKTREE_PREFIX}{suffix}"));
    let wt_dir = parse_backtest_working_dir(wt_path.to_string_lossy().into_owned())?;
    reserve_scratch_worktree_dir(scratch_dir, &wt_path)?;

    let add_res = run_git_command_with_program_with_interrupt(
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
        interrupt,
    );
    if let Err(err) = add_res {
        remove_scratch_worktree(runner, repo_path, &wt_path, timeout);
        *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
        return Err(err);
    }

    let spec = detector_command_spec(kind, candidate, wt_dir, programs);
    let exec_res = run_with_isolated_target(runner, clock, &spec, target_dir, timeout, interrupt);

    remove_scratch_worktree(runner, repo_path, &wt_path, timeout);
    *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
    exec_res
}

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
    evaluate_commit_in_detached_worktree_with_interrupt(
        runner,
        clock,
        temp_id,
        programs,
        repo_path,
        scratch_dir,
        target_dir,
        label,
        commit_oid,
        kind,
        candidate,
        timeout,
        cleaned_worktrees,
        None,
    )
}

verin::verus! {
    /// Byte length of the ASCII `XY ` header prefix in a `git status --porcelain -z` record (`3`).
    const PORCELAIN_HEADER_BYTES: usize = 3;

    /// Closed classification of a validated `git status --porcelain -z` entry header.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PorcelainEntryKind {
        /// Single-path entry (`XY <path>\0`).
        SinglePath,
        /// Two-path rename or copy entry (`XY <new_path>\0<orig_path>\0`).
        RenameOrCopy,
    }

    /// Closed two-state NUL-record parser state for `git status --porcelain -z`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PorcelainParseState {
        /// Expecting a new `XY <path>` entry field (or clean end of stream).
        ExpectEntry,
        /// Expecting the mandatory non-empty `<orig_path>` field immediately
        /// following a rename or copy entry.
        ExpectOrigPath,
    }

    /// Closed step outcome of advancing [`PorcelainParseState`] on one NUL-delimited field.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PorcelainStepOutcome {
        /// Valid entry header whose destination path begins at byte offset `3`
        /// (proven UTF-8-safe because bytes `0..3` are verified ASCII `< 0x80` and `len > 3`).
        EmitPath {
            /// Next parser state after recording the destination path.
            next_state: PorcelainParseState,
        },
        /// Consumed the mandatory non-empty `<orig_path>` field of a rename or copy entry.
        ConsumedOrigPath,
        /// Malformed NUL-delimited field; fail closed.
        Malformed,
    }

    /// Spec classification of the exact 35 legal changed-file `git-status(1)`
    /// Porcelain v1 `XY` pairs (25 single-path + 10 rename/copy; rejects `!!`
    /// ignored, `  ` unmodified, and all 29 impossible tracked combinations).
    spec fn spec_classify_porcelain_xy(x: u8, y: u8) -> Option<PorcelainEntryKind> {
        match (x, y) {
            // Rename or copy entries (10 pairs: 8 index R/C + 2 worktree R/C).
            (b'R' | b'C', b' ' | b'M' | b'T' | b'D') | (b' ', b'R' | b'C') => {
                Some(PorcelainEntryKind::RenameOrCopy)
            }
            // Worktree-only non-rename/copy changes (4 pairs).
            (b' ', b'M' | b'T' | b'A' | b'D')
            // Index modified, type-changed, or added with optional worktree change (12 pairs).
            | (b'M' | b'T' | b'A', b' ' | b'M' | b'T' | b'D')
            // Index deleted (`D `) plus unmerged `DD` / `DU` (3 pairs).
            | (b'D', b' ' | b'D' | b'U')
            // Remaining unmerged conflict states (`AA`, `AU`, `UD`, `UA`, `UU`; 5 pairs).
            | (b'A', b'A' | b'U')
            | (b'U', b'D' | b'A' | b'U')
            // Untracked path (1 pair).
            | (b'?', b'?') => Some(PorcelainEntryKind::SinglePath),
            _ => None,
        }
    }

    /// Spec predicate: `true` iff `(x, y)` is one of the 35 legal changed-file
    /// `git-status(1)` Porcelain v1 `XY` pairs.
    spec fn spec_is_valid_porcelain_xy(x: u8, y: u8) -> bool {
        spec_classify_porcelain_xy(x, y) is Some
    }

    /// Spec predicate: `true` iff `(x, y)` is one of the 10 legal rename (`R`) or
    /// copy (`C`) pairs carrying a mandatory second NUL-terminated `<orig_path>` field.
    spec fn spec_is_rename_or_copy_xy(x: u8, y: u8) -> bool {
        spec_classify_porcelain_xy(x, y) == Some(PorcelainEntryKind::RenameOrCopy)
    }

    /// Spec predicate: `true` iff `bytes` begins with a valid 3-byte ASCII `XY ` header
    /// followed by a non-empty path.
    spec fn spec_is_valid_porcelain_header(bytes: Seq<u8>) -> bool {
        bytes.len() > PORCELAIN_HEADER_BYTES
            && spec_is_valid_porcelain_xy(bytes[0], bytes[1])
            && bytes[2] == b' '
    }

    /// Pure specification of `git status --porcelain -z` entry header classification.
    spec fn spec_classify_porcelain_header(
        bytes: Seq<u8>,
    ) -> Option<PorcelainEntryKind> {
        if bytes.len() <= PORCELAIN_HEADER_BYTES || bytes[2] != b' ' {
            None
        } else {
            spec_classify_porcelain_xy(bytes[0], bytes[1])
        }
    }

    /// Pure specification of advancing [`PorcelainParseState`] on one NUL-delimited field.
    spec fn spec_step_porcelain_field(
        state: PorcelainParseState,
        field_bytes: Seq<u8>,
    ) -> PorcelainStepOutcome {
        match state {
            PorcelainParseState::ExpectEntry => match spec_classify_porcelain_header(field_bytes) {
                Some(PorcelainEntryKind::SinglePath) => PorcelainStepOutcome::EmitPath {
                    next_state: PorcelainParseState::ExpectEntry,
                },
                Some(PorcelainEntryKind::RenameOrCopy) => PorcelainStepOutcome::EmitPath {
                    next_state: PorcelainParseState::ExpectOrigPath,
                },
                None => PorcelainStepOutcome::Malformed,
            },
            PorcelainParseState::ExpectOrigPath => {
                if field_bytes.len() > 0 {
                    PorcelainStepOutcome::ConsumedOrigPath
                } else {
                    PorcelainStepOutcome::Malformed
                }
            }
        }
    }

    /// Pure specification of whether [`PorcelainParseState`] represents a complete stream.
    spec fn spec_porcelain_parse_state_is_complete(state: PorcelainParseState) -> bool {
        state == PorcelainParseState::ExpectEntry
    }

    #[inline]
    const fn classify_porcelain_xy(x: u8, y: u8) -> (out: Option<PorcelainEntryKind>)
        ensures
            out == spec_classify_porcelain_xy(x, y),
            out is Some ==> (x < 0x80u8 && y < 0x80u8),
    {
        match (x, y) {
            (b'R' | b'C', b' ' | b'M' | b'T' | b'D') | (b' ', b'R' | b'C') => {
                Some(PorcelainEntryKind::RenameOrCopy)
            }
            (b' ', b'M' | b'T' | b'A' | b'D')
            | (b'M' | b'T' | b'A', b' ' | b'M' | b'T' | b'D')
            | (b'D', b' ' | b'D' | b'U')
            | (b'A', b'A' | b'U')
            | (b'U', b'D' | b'A' | b'U')
            | (b'?', b'?') => Some(PorcelainEntryKind::SinglePath),
            _ => None,
        }
    }

    #[inline]
    fn classify_porcelain_header(bytes: &[u8]) -> (out: Option<PorcelainEntryKind>)
        ensures
            out == spec_classify_porcelain_header(bytes@),
            out is Some ==> (
                bytes@.len() > PORCELAIN_HEADER_BYTES
                    && bytes@[0] < 0x80u8
                    && bytes@[1] < 0x80u8
                    && bytes@[2] == b' '
            ),
    {
        if bytes.len() <= PORCELAIN_HEADER_BYTES || bytes[2] != b' ' {
            return None;
        }
        classify_porcelain_xy(bytes[0], bytes[1])
    }

    #[inline]
    fn step_porcelain_field(
        state: PorcelainParseState,
        field_bytes: &[u8],
    ) -> (out: PorcelainStepOutcome)
        ensures
            out == spec_step_porcelain_field(state, field_bytes@),
            out matches PorcelainStepOutcome::EmitPath { .. } ==> (
                field_bytes@.len() > PORCELAIN_HEADER_BYTES
                    && field_bytes@[0] < 0x80u8
                    && field_bytes@[1] < 0x80u8
                    && field_bytes@[2] == b' '
            ),
    {
        match state {
            PorcelainParseState::ExpectEntry => match classify_porcelain_header(field_bytes) {
                Some(PorcelainEntryKind::SinglePath) => {
                    PorcelainStepOutcome::EmitPath { next_state: PorcelainParseState::ExpectEntry }
                }
                Some(PorcelainEntryKind::RenameOrCopy) => PorcelainStepOutcome::EmitPath {
                    next_state: PorcelainParseState::ExpectOrigPath,
                },
                None => PorcelainStepOutcome::Malformed,
            },
            PorcelainParseState::ExpectOrigPath => {
                if field_bytes.is_empty() {
                    PorcelainStepOutcome::Malformed
                } else {
                    PorcelainStepOutcome::ConsumedOrigPath
                }
            }
        }
    }

    #[inline]
    const fn porcelain_parse_state_is_complete(state: PorcelainParseState) -> (out: bool)
        ensures
            out == spec_porcelain_parse_state_is_complete(state),
    {
        matches!(state, PorcelainParseState::ExpectEntry)
    }

    /// Formal proof that every accepted porcelain header has strictly more than
    /// three bytes, all-ASCII bytes `0..3` ending with a space separator (so
    /// byte offset `3` is a valid UTF-8 boundary), and a non-empty suffix from
    /// offset `3` onward. Verbatim slice copying happens in
    /// `parse_porcelain_changed_files`.
    #[cfg(verus_keep_ghost)]
    proof fn lemma_porcelain_header_ascii_boundary(bytes: Seq<u8>)
        requires
            spec_classify_porcelain_header(bytes) is Some,
        ensures
            bytes.len() > PORCELAIN_HEADER_BYTES,
            bytes[0] < 0x80u8,
            bytes[1] < 0x80u8,
            bytes[2] == b' ',
            bytes.subrange(PORCELAIN_HEADER_BYTES as int, bytes.len() as int).len() >= 1,
    {
    }

    /// Formal proof that leading-space repository paths (such as `" M  b/f"` or
    /// `" M  "`) are classified as valid headers whose path slice preserves the
    /// leading space byte verbatim.
    #[cfg(verus_keep_ghost)]
    proof fn lemma_porcelain_leading_space_path_preserved(bytes: Seq<u8>)
        requires
            spec_is_valid_porcelain_header(bytes),
            bytes[PORCELAIN_HEADER_BYTES as int] == b' ',
        ensures
            spec_classify_porcelain_header(bytes) is Some,
            bytes.subrange(PORCELAIN_HEADER_BYTES as int, bytes.len() as int)[0] == b' ',
    {
    }

    /// Formal proof that non-ASCII bytes in header positions `0..3` or a
    /// non-space separator at byte `2` are always rejected before slicing.
    #[cfg(verus_keep_ghost)]
    proof fn lemma_porcelain_non_ascii_header_rejected(bytes: Seq<u8>)
        requires
            (bytes.len() > 0 && bytes[0] >= 0x80u8)
                || (bytes.len() > 1 && bytes[1] >= 0x80u8)
                || (bytes.len() > 2 && bytes[2] != b' '),
        ensures
            spec_classify_porcelain_header(bytes) is None,
    {
    }

    /// Formal proof that stepping a rename or copy entry transitions the parser
    /// into an incomplete state that cannot complete until a non-empty
    /// NUL-delimited `<orig_path>` field is consumed (and rejects an empty
    /// `<orig_path>` field).
    #[cfg(verus_keep_ghost)]
    proof fn lemma_porcelain_rename_or_copy_requires_orig_path(
        header_bytes: Seq<u8>,
        orig_bytes: Seq<u8>,
    )
        requires
            spec_classify_porcelain_header(header_bytes) == Some(PorcelainEntryKind::RenameOrCopy),
        ensures
            spec_is_rename_or_copy_xy(header_bytes[0], header_bytes[1]),
            spec_step_porcelain_field(PorcelainParseState::ExpectEntry, header_bytes)
                == (PorcelainStepOutcome::EmitPath {
                    next_state: PorcelainParseState::ExpectOrigPath,
                }),
            !spec_porcelain_parse_state_is_complete(PorcelainParseState::ExpectOrigPath),
            orig_bytes.len() == 0 ==> spec_step_porcelain_field(
                PorcelainParseState::ExpectOrigPath,
                orig_bytes,
            ) == PorcelainStepOutcome::Malformed,
            orig_bytes.len() > 0 ==> spec_step_porcelain_field(
                PorcelainParseState::ExpectOrigPath,
                orig_bytes,
            ) == PorcelainStepOutcome::ConsumedOrigPath,
            spec_porcelain_parse_state_is_complete(PorcelainParseState::ExpectEntry),
    {
    }

    /// Formal proof that ignored (`!!`), unmodified (`  `), and invalid unmerged
    /// pairings (where `U` is combined with a non-conflict status byte) are rejected
    /// by the exact `git-status(1)` Porcelain v1 `XY` table.
    #[cfg(verus_keep_ghost)]
    proof fn lemma_porcelain_xy_rejects_ignored_unmodified_and_invalid_unmerged(x: u8, y: u8)
        requires
            (x == b'!' && y == b'!')
                || (x == b' ' && y == b' ')
                || (x == b'U' && y != b'D' && y != b'A' && y != b'U')
                || (y == b'U' && x != b'A' && x != b'D' && x != b'U'),
        ensures
            spec_classify_porcelain_xy(x, y) is None,
    {
    }
}

/// Parse repository-relative changed file paths from `git status --porcelain -z` stdout.
///
/// Preserves exact unquoted path bytes (including leading or trailing spaces,
/// space-only filenames, quotes, and non-ASCII UTF-8), emits the destination
/// path while consuming the mandatory `<orig_path>` field for rename (`R`) and
/// copy (`C`) entries, and fails closed on missing NUL terminators, malformed
/// status headers, empty paths, or truncated rename or copy records.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if `stdout` is non-empty without a
/// trailing NUL terminator, contains a malformed `XY <path>` entry header or
/// empty path, or omits or empties the mandatory `<orig_path>` field of a
/// rename or copy entry.
pub fn parse_porcelain_changed_files(stdout: &str) -> Result<Vec<String>, RunnerError> {
    if stdout.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = stdout.strip_suffix('\0') else {
        return Err(backtest_err(
            "git_status",
            "git status --porcelain -z output must be NUL-terminated",
        ));
    };
    let mut state = PorcelainParseState::ExpectEntry;
    let mut files = Vec::new();
    for field in body.split('\0') {
        match step_porcelain_field(state, field.as_bytes()) {
            PorcelainStepOutcome::EmitPath { next_state } => {
                // Verus proves `field.as_bytes().len() > 3` and bytes `0..3` are ASCII `< 0x80`,
                // so byte index `PORCELAIN_HEADER_BYTES` (`3`) is always a valid non-empty UTF-8
                // char boundary.
                files.push(field[PORCELAIN_HEADER_BYTES..].to_owned());
                state = next_state;
            }
            PorcelainStepOutcome::ConsumedOrigPath => {
                state = PorcelainParseState::ExpectEntry;
            }
            PorcelainStepOutcome::Malformed => {
                return Err(backtest_err(
                    "git_status",
                    "malformed record in git status --porcelain -z output",
                ));
            }
        }
    }
    if !porcelain_parse_state_is_complete(state) {
        return Err(backtest_err(
            "git_status",
            "truncated rename or copy record in git status --porcelain -z output",
        ));
    }
    Ok(files)
}

verin::verus! {
    /// Closed three-state outcome of queueing a `dag-chart` burn-down task.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum QueuePlanTaskDisposition {
        /// `dag-chart add` queued a new burn-down task.
        QueuedNew,
        /// `dag-chart add` reported an existing task whose verified rule and candidate match.
        ReusedExisting,
        /// `dag-chart add` reported a conflicting existing task or failed for another reason.
        Failed,
    }

    #[inline]
    const fn queue_disposition_is_success_verified(
        disposition: QueuePlanTaskDisposition,
    ) -> (out: bool)
        ensures
            out <==> (
                disposition == QueuePlanTaskDisposition::QueuedNew
                    || disposition == QueuePlanTaskDisposition::ReusedExisting
            ),
    {
        matches!(
            disposition,
            QueuePlanTaskDisposition::QueuedNew | QueuePlanTaskDisposition::ReusedExisting
        )
    }

    #[inline]
    const fn classify_queue_plan_task_outcome_verified(
        add_succeeded: bool,
        duplicate_reported: bool,
        existing_matches_rule_and_candidate: bool,
    ) -> (out: QueuePlanTaskDisposition)
        ensures
            add_succeeded ==> out == QueuePlanTaskDisposition::QueuedNew,
            (!add_succeeded && duplicate_reported && existing_matches_rule_and_candidate)
                ==> out == QueuePlanTaskDisposition::ReusedExisting,
            (!add_succeeded && (!duplicate_reported || !existing_matches_rule_and_candidate))
                ==> out == QueuePlanTaskDisposition::Failed,
            (out == QueuePlanTaskDisposition::QueuedNew
                || out == QueuePlanTaskDisposition::ReusedExisting)
                <==> (
                    add_succeeded
                        || (duplicate_reported && existing_matches_rule_and_candidate)
                ),
    {
        if add_succeeded {
            QueuePlanTaskDisposition::QueuedNew
        } else if duplicate_reported && existing_matches_rule_and_candidate {
            QueuePlanTaskDisposition::ReusedExisting
        } else {
            QueuePlanTaskDisposition::Failed
        }
    }
}

impl QueuePlanTaskDisposition {
    /// Return `true` iff this queue disposition permits committing the
    /// backtest observation to the causal signal log.
    #[inline]
    #[must_use]
    pub const fn is_success(self) -> bool {
        queue_disposition_is_success_verified(self)
    }
}

/// Classify the fail-closed disposition of queueing a `dag-chart` burn-down task.
///
/// Succeeds only when `dag-chart add` exits cleanly ([`QueuePlanTaskDisposition::QueuedNew`])
/// or when a duplicate-task error is corroborated by an existing task matching the same
/// rule and candidate ([`QueuePlanTaskDisposition::ReusedExisting`]).
#[inline]
#[must_use]
pub const fn classify_queue_plan_task_outcome(
    add_succeeded: bool,
    duplicate_reported: bool,
    existing_matches_rule_and_candidate: bool,
) -> QueuePlanTaskDisposition {
    classify_queue_plan_task_outcome_verified(
        add_succeeded,
        duplicate_reported,
        existing_matches_rule_and_candidate,
    )
}

/// Resolve the `dag-chart` plan path for [`BurndownMode::QueuePlanTask`].
///
/// Uses an explicit `--plan-file` as supplied, and otherwise resolves
/// [`DEFAULT_BACKTEST_PLAN_FILE`] relative to `repo_path` so `--repo <path>`
/// targets `<repo>/plan.yaml` rather than the caller's working directory.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the resolved default path
/// violates [`PlanPath`] bounds.
pub fn resolve_backtest_plan_file(
    repo_path: &WatchRepoPath,
    plan_file: Option<&PlanPath>,
) -> Result<PlanPath, RunnerError> {
    if let Some(explicit) = plan_file {
        return Ok(explicit.clone());
    }
    let joined = Path::new(repo_path.as_str()).join(DEFAULT_BACKTEST_PLAN_FILE);
    PlanPath::try_new(joined.to_string_lossy().into_owned())
        .map_err(|err| backtest_err("plan_file", err.to_string()))
}

fn format_burndown_task_title_arg(rule_id: &RuleId) -> CommandArg {
    CommandArg::concat_short([
        short_command_arg!("Burn down ratified rule "),
        ShortCommandArg::from_domain(rule_id),
    ])
}

/// Format the canonical `dag-chart` task title for a burn-down task of `rule_id`.
#[must_use]
pub fn format_burndown_task_title(rule_id: &RuleId) -> String {
    format_burndown_task_title_arg(rule_id).into_inner()
}

fn detector_kind_short_arg(kind: CandidateDetectorKind) -> ShortCommandArg {
    match kind {
        CandidateDetectorKind::ClippyConfig => short_command_arg!("clippy_config"),
        CandidateDetectorKind::AstGrepRule => short_command_arg!("ast_grep_rule"),
        CandidateDetectorKind::XtaskVerifyCheck => short_command_arg!("xtask_verify_check"),
        CandidateDetectorKind::GeneratorImprovement => short_command_arg!("generator_improvement"),
    }
}

fn format_burndown_task_description_arg(
    detector_kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    fix_commit: &GitOid,
) -> CommandArg {
    CommandArg::concat_short([
        short_command_arg!("Apply ratified "),
        detector_kind_short_arg(detector_kind),
        short_command_arg!(" candidate `"),
        ShortCommandArg::from(candidate),
        short_command_arg!("` from fix commit "),
        crate::types::git_oid_short_arg(fix_commit),
    ])
}

/// Format the canonical `dag-chart` task description for a burn-down task.
#[must_use]
pub fn format_burndown_task_description(
    detector_kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    fix_commit: &GitOid,
) -> String {
    format_burndown_task_description_arg(detector_kind, candidate, fix_commit).into_inner()
}

fn dag_chart_add_command_spec_validated(
    programs: &BacktestPrograms,
    plan_file: &PlanPath,
    task_id: CommandArg,
    title: CommandArg,
    description: CommandArg,
) -> CommandSpec {
    CommandSpec {
        program: programs.dag_chart.clone(),
        args: CommandArgs::from_validated_array([
            static_command_arg!("--file"),
            CommandArg::from(plan_file),
            static_command_arg!("add"),
            static_command_arg!("--title"),
            title,
            static_command_arg!("--description"),
            description,
            task_id,
        ]),
        stdin: CommandStdin::empty(),
        working_dir: None,
    }
}

fn dag_chart_show_command_spec_validated(
    programs: &BacktestPrograms,
    plan_file: &PlanPath,
    task_id: CommandArg,
) -> CommandSpec {
    CommandSpec {
        program: programs.dag_chart.clone(),
        args: CommandArgs::from_validated_array([
            static_command_arg!("--file"),
            CommandArg::from(plan_file),
            static_command_arg!("show"),
            task_id,
        ]),
        stdin: CommandStdin::empty(),
        working_dir: None,
    }
}

/// Build the bounded [`CommandSpec`] for adding a pending burn-down task via
/// `dag-chart --file <plan> add --title <title> --description <description> <id>`.
///
/// # Errors
///
/// Returns [`CommandArgsError`] if any argument contains an embedded NUL (`\0`) byte.
pub fn dag_chart_add_command_spec(
    programs: &BacktestPrograms,
    plan_file: &PlanPath,
    task_id: &str,
    title: &str,
    description: &str,
) -> Result<CommandSpec, CommandArgsError> {
    let args = CommandArgs::from_array([
        "--file".to_owned(),
        plan_file.as_str().to_owned(),
        "add".to_owned(),
        "--title".to_owned(),
        title.to_owned(),
        "--description".to_owned(),
        description.to_owned(),
        task_id.to_owned(),
    ])?;
    Ok(CommandSpec {
        program: programs.dag_chart.clone(),
        args,
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

/// Build the bounded [`CommandSpec`] for inspecting an existing plan task via
/// `dag-chart --file <plan> show <id>`.
///
/// # Errors
///
/// Returns [`CommandArgsError`] if any argument contains an embedded NUL (`\0`) byte.
pub fn dag_chart_show_command_spec(
    programs: &BacktestPrograms,
    plan_file: &PlanPath,
    task_id: &str,
) -> Result<CommandSpec, CommandArgsError> {
    let args = CommandArgs::from_array([
        "--file".to_owned(),
        plan_file.as_str().to_owned(),
        "show".to_owned(),
        task_id.to_owned(),
    ])?;
    Ok(CommandSpec {
        program: programs.dag_chart.clone(),
        args,
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

/// Return `true` iff `stderr` from `dag-chart add` reports that `task_id` already exists.
#[must_use]
pub fn is_dag_chart_duplicate_task_stderr(stderr: &str, task_id: &str) -> bool {
    let expected = format!("task already exists: {task_id}");
    stderr.lines().any(|line| {
        let trimmed = line.trim_ascii();
        trimmed == expected || trimmed.strip_prefix("Error: ") == Some(expected.as_str())
    })
}

#[derive(serde::Deserialize)]
struct ExistingDagChartTaskDto {
    id: String,
    title: Option<String>,
    description: Option<String>,
}

/// Verify whether a `dag-chart show` JSON record matches the requested burn-down
/// `task_id`, `rule_id`, `detector_kind`, and `candidate` (independent of which
/// historical `fix_commit` originally queued the burn-down task).
#[must_use]
pub fn existing_burndown_task_matches_json(
    show_stdout: &str,
    expected_task_id: &str,
    expected_rule_id: &RuleId,
    expected_detector_kind: CandidateDetectorKind,
    expected_candidate: &CandidateSpec,
) -> bool {
    let Ok(existing) = serde_json::from_str::<ExistingDagChartTaskDto>(show_stdout) else {
        return false;
    };
    let expected_title = format_burndown_task_title(expected_rule_id);
    if existing.id != expected_task_id || existing.title.as_deref() != Some(expected_title.as_str())
    {
        return false;
    }
    let Some(description) = existing.description.as_deref() else {
        return false;
    };
    let Some((head, fix_oid_raw)) = description.rsplit_once(" from fix commit ") else {
        return false;
    };
    let expected_head = format!(
        "Apply ratified {} candidate `{}`",
        expected_detector_kind.as_str(),
        expected_candidate.as_str(),
    );
    head == expected_head
        && GitOid::try_new(fix_oid_raw).is_ok_and(|oid| oid.as_str() == fix_oid_raw)
}

fn run_timed_command_with_interrupt(
    runner: &mut dyn ProcessRunner,
    spec: &CommandSpec,
    timeout: CliTimeoutSecs,
    operation: &'static str,
    interrupt: Option<&AtomicBool>,
) -> Result<ProcessOutput, RunnerError> {
    if let Some(flag) = interrupt {
        runner
            .run_cancellable_with_timeout(spec, timeout, flag)
            .map_err(|err| RunnerError::Io { operation, detail: err.to_string() })?
            .filter(|_| !flag.load(Ordering::Acquire))
            .ok_or(RunnerError::Interrupted)
    } else {
        runner
            .run_with_timeout(spec, timeout)
            .map_err(|err| RunnerError::Io { operation, detail: err.to_string() })
    }
}

fn execute_queue_plan_task_burndown(
    runner: &mut dyn ProcessRunner,
    programs: &BacktestPrograms,
    opts: &BablFBacktestOptions,
    plan_file: &PlanPath,
    rule_id: &RuleId,
    interrupt: Option<&AtomicBool>,
) -> Result<BurndownReport, RunnerError> {
    let task_id_arg = derive_burndown_task_id_arg(rule_id);
    let task_id = task_id_arg.as_str().to_owned();
    let title_arg = format_burndown_task_title_arg(rule_id);
    let description_arg =
        format_burndown_task_description_arg(opts.detector_kind, &opts.candidate, &opts.fix_commit);
    let add_spec = dag_chart_add_command_spec_validated(
        programs,
        plan_file,
        task_id_arg.clone(),
        title_arg,
        description_arg,
    );
    let add_output = run_timed_command_with_interrupt(
        runner,
        &add_spec,
        opts.timeout_secs,
        "run dag-chart burn-down task queue",
        interrupt,
    )?;

    let add_succeeded = add_output.exit.is_success();
    let duplicate_reported =
        !add_succeeded && is_dag_chart_duplicate_task_stderr(&add_output.stderr, &task_id);
    let mut failure_detail = String::new();
    let existing_matches = if duplicate_reported {
        let show_spec = dag_chart_show_command_spec_validated(programs, plan_file, task_id_arg);
        match run_timed_command_with_interrupt(
            runner,
            &show_spec,
            opts.timeout_secs,
            "inspect existing plan task",
            interrupt,
        ) {
            Ok(show_output) if show_output.exit.is_success() => {
                let matches = existing_burndown_task_matches_json(
                    &show_output.stdout,
                    &task_id,
                    rule_id,
                    opts.detector_kind,
                    &opts.candidate,
                );
                if !matches {
                    failure_detail = format!(
                        "existing plan task `{task_id}` does not match rule `{}` and {} candidate `{}`",
                        rule_id.as_str(),
                        opts.detector_kind.as_str(),
                        opts.candidate.as_str(),
                    );
                }
                matches
            }
            Ok(show_output) => {
                failure_detail = format!(
                    "dag-chart show failed with {}: {}",
                    show_output.exit,
                    show_output.stderr.trim_ascii()
                );
                false
            }
            Err(RunnerError::Interrupted) => return Err(RunnerError::Interrupted),
            Err(err) => {
                failure_detail = format!("failed to inspect existing plan task `{task_id}`: {err}");
                false
            }
        }
    } else {
        false
    };

    let disposition =
        classify_queue_plan_task_outcome(add_succeeded, duplicate_reported, existing_matches);
    if !disposition.is_success() {
        if failure_detail.is_empty() {
            failure_detail = format!(
                "dag-chart exited with {}: {}",
                add_output.exit,
                add_output.stderr.trim_ascii()
            );
        }
        return Err(RunnerError::Io {
            operation: "run dag-chart burn-down task queue",
            detail: failure_detail,
        });
    }

    Ok(BurndownReport {
        mode: BurndownMode::QueuePlanTask,
        gate_status: BurndownGateStatus::Permitted,
        candidate_check: None,
        autofix_tool: None,
        plan_file: Some(plan_file.as_str().to_owned()),
        queued_task_id: Some(task_id),
        draft_branch: None,
        changed_files: Vec::new(),
    })
}

fn verify_draft_branch_available(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    branch_name: &str,
    timeout: CliTimeoutSecs,
    interrupt: Option<&AtomicBool>,
) -> Result<(), RunnerError> {
    let ref_name = format!("refs/heads/{branch_name}");
    let output = run_git_output_with_program(
        runner,
        "git",
        repo_path,
        vec!["show-ref".to_owned(), "--verify".to_owned(), "--quiet".to_owned(), ref_name],
        timeout,
        interrupt,
    )?;
    match classify_draft_branch_ref_check(output.exit) {
        DraftBranchRefAvailability::Available => Ok(()),
        DraftBranchRefAvailability::AlreadyExists => Err(backtest_err(
            "draft_branch",
            format!(
                "draft branch `{branch_name}` already exists; refusing to overwrite or delete an existing branch"
            ),
        )),
        DraftBranchRefAvailability::CheckFailed => {
            let stderr = output.stderr.trim_ascii();
            Err(RunnerError::Io {
                operation: "verify draft branch availability",
                detail: format!("git show-ref exited with {}: {stderr}", output.exit),
            })
        }
    }
}

fn rollback_created_draft_branch(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    branch_name: &str,
    expected_oid: &GitOid,
    timeout_secs: CliTimeoutSecs,
) {
    let ref_name = format!("refs/heads/{branch_name}");
    drop(run_git_command_with_program(
        runner,
        "git",
        repo_path,
        vec![
            "update-ref".to_owned(),
            "--no-deref".to_owned(),
            "-d".to_owned(),
            ref_name,
            expected_oid.as_str().to_owned(),
        ],
        timeout_secs,
    ));
}

fn commit_and_create_draft_branch(
    runner: &mut dyn ProcessRunner,
    draft_repo: &WatchRepoPath,
    rule_id: &RuleId,
    branch_name: &str,
    timeout_secs: CliTimeoutSecs,
    interrupt: Option<&AtomicBool>,
) -> Result<(String, GitOid), RunnerError> {
    drop(run_git_command_with_program_with_interrupt(
        runner,
        "git",
        draft_repo,
        vec!["add".to_owned(), "-A".to_owned()],
        timeout_secs,
        interrupt,
    )?);
    let commit_msg = format!("Refactor apply ratified {} autofix burn-down", rule_id.as_str());
    drop(run_git_command_with_program_with_interrupt(
        runner,
        "git",
        draft_repo,
        vec!["commit".to_owned(), "-m".to_owned(), commit_msg],
        timeout_secs,
        interrupt,
    )?);
    let head_stdout = run_git_command_with_program_with_interrupt(
        runner,
        "git",
        draft_repo,
        vec!["rev-parse".to_owned(), "--verify".to_owned(), "HEAD".to_owned()],
        timeout_secs,
        interrupt,
    )?;
    let draft_oid = GitOid::try_new(head_stdout.trim()).map_err(|err| RunnerError::Io {
        operation: "resolve created draft commit OID",
        detail: err.to_string(),
    })?;
    if let Err(err) = run_git_command_with_program(
        runner,
        "git",
        draft_repo,
        vec!["branch".to_owned(), branch_name.to_owned(), draft_oid.as_str().to_owned()],
        timeout_secs,
    ) {
        check_optional_interrupt(interrupt)?;
        return Err(err);
    }
    Ok((branch_name.to_owned(), draft_oid))
}
#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing detached draft worktree creation, autofix execution, post-commit branch creation, and unconditional cleanup"
)]
fn execute_draft_branch_burndown_with_staged_rule(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    programs: &BacktestPrograms,
    opts: &BablFBacktestOptions,
    rule_id: &RuleId,
    tool: AutofixToolKind,
    effective_candidate: &CandidateSpec,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    branch_name: &str,
    cleaned_worktrees: &mut u32,
    interrupt: Option<&AtomicBool>,
) -> Result<(BurndownReport, Option<(String, GitOid)>), RunnerError> {
    let short_oid = &opts.fix_commit.as_str()[..12];
    let suffix = format!("draft-{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let wt_path = scratch_dir.join(format!("{BACKTEST_WORKTREE_PREFIX}{suffix}"));
    let wt_dir = parse_backtest_working_dir(wt_path.to_string_lossy().into_owned())?;

    verify_draft_branch_available(
        runner,
        &opts.repo_path,
        branch_name,
        opts.timeout_secs,
        interrupt,
    )?;
    reserve_scratch_worktree_dir(scratch_dir, &wt_path)?;

    let add_res = run_git_command_with_program_with_interrupt(
        runner,
        "git",
        &opts.repo_path,
        vec![
            "worktree".to_owned(),
            "add".to_owned(),
            "--detach".to_owned(),
            wt_dir.as_str().to_owned(),
            opts.fix_commit.as_str().to_owned(),
        ],
        opts.timeout_secs,
        interrupt,
    );
    if let Err(err) = add_res {
        remove_scratch_worktree(runner, &opts.repo_path, &wt_path, opts.timeout_secs);
        *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
        return Err(err);
    }

    let wt_repo = parse_backtest_repo_path(wt_dir.as_str().to_owned());
    let work_res = wt_repo.and_then(|draft_repo| {
        let fix_spec = autofix_command_spec(tool, effective_candidate, wt_dir, programs);
        let (fix_out, _) = run_with_isolated_target(
            runner,
            clock,
            &fix_spec,
            target_dir,
            opts.timeout_secs,
            interrupt,
        )?;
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
        let porcelain = run_git_command_with_program_with_interrupt(
            runner,
            "git",
            &draft_repo,
            vec![
                "status".to_owned(),
                "--porcelain".to_owned(),
                "-z".to_owned(),
                "--untracked-files=all".to_owned(),
            ],
            opts.timeout_secs,
            interrupt,
        )?;
        let changed_files = parse_porcelain_changed_files(&porcelain)?;
        let draft_branch = match decide_draft_branch_commit(!changed_files.is_empty()) {
            DraftBranchCommitAction::SkipNoChanges => None,
            DraftBranchCommitAction::CommitAndCreateBranch => Some(commit_and_create_draft_branch(
                runner,
                &draft_repo,
                rule_id,
                branch_name,
                opts.timeout_secs,
                interrupt,
            )?),
        };
        Ok((draft_branch, changed_files))
    });

    remove_scratch_worktree(runner, &opts.repo_path, &wt_path, opts.timeout_secs);
    *cleaned_worktrees = cleaned_worktrees.saturating_add(1);
    let (created_draft, changed_files) = work_res?;
    let draft_branch = created_draft.as_ref().map(|(branch, _)| branch.clone());

    Ok((
        BurndownReport {
            mode: BurndownMode::DraftBranch,
            gate_status: BurndownGateStatus::Permitted,
            candidate_check: None,
            autofix_tool: Some(tool),
            plan_file: None,
            queued_task_id: None,
            draft_branch,
            changed_files,
        },
        created_draft,
    ))
}

/// Execute sandboxed draft-branch autofix burn-down in an isolated detached worktree.
///
/// Fails closed before starting autofix if `branch_name` is protected/invalid or already
/// exists, stages any required `AstGrepRule` YAML rule file into a run-unique directory
/// under `scratch_dir`, creates the draft branch only after commit succeeds (without `-f`,
/// so a pre-existing branch is never deleted or moved), leaves no branch behind when
/// autofix changes zero files or any step fails, and always removes the detached scratch
/// worktree and any staged rule directory.
///
/// # Errors
///
/// Returns [`RunnerError`] if `branch_name` is unsafe or already exists, rule-file
/// resolution or staging fails, branch availability cannot be verified, worktree creation
/// fails, autofix execution fails, or status, staging, commit, or branch creation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing detached draft worktree creation, autofix execution, post-commit branch creation, and unconditional cleanup"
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
    if !classify_draft_branch_name(branch_name).is_safe_draft() {
        return Err(backtest_err(
            "draft_branch",
            format!("draft branch `{branch_name}` is protected or invalid"),
        ));
    }
    let resolved = resolve_candidate_content(&opts.repo_path, opts.detector_kind, &opts.candidate)?;
    let tool = resolve_draft_autofix_tool(
        opts.detector_kind,
        &opts.candidate,
        opts.autofix_tool,
        resolved.as_bytes(),
    )?;
    let staged_rule = match resolved.required_rule_bytes() {
        Some(bytes) => {
            Some(prepare_staged_rule_file(scratch_dir, &opts.fix_commit, temp_id, bytes)?)
        }
        None => None,
    };
    let effective_candidate =
        staged_rule.as_ref().map_or(&opts.candidate, |staged| &staged.rule_spec);
    let res = execute_draft_branch_burndown_with_staged_rule(
        runner,
        clock,
        temp_id,
        programs,
        opts,
        rule_id,
        tool,
        effective_candidate,
        scratch_dir,
        target_dir,
        branch_name,
        cleaned_worktrees,
        None,
    );
    if let Some(staged) = &staged_rule {
        drop(fs::remove_dir_all(&staged.stage_dir));
    }
    res.map(|(report, _)| report)
}

#[derive(Clone)]
enum VerifiedBurndownPlan<'a> {
    Disabled,
    QueuePlanTask { plan_file: PlanPath, candidate_check: RatifiedCandidateCheck },
    DraftBranch { branch: &'a str, tool: AutofixToolKind, candidate_check: RatifiedCandidateCheck },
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
    effective_candidate: &CandidateSpec,
    rule_file_bytes: Option<&[u8]>,
    rule_id: &RuleId,
    candidate_digest: &str,
    parent_commit: &GitOid,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    programs: &BacktestPrograms,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    cleaned_worktrees: &mut u32,
    interrupt: Option<&AtomicBool>,
) -> Result<EvaluatedBacktest, RunnerError> {
    let (pre_out, pre_ms) = evaluate_commit_in_detached_worktree_with_interrupt(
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
        effective_candidate,
        opts.timeout_secs,
        cleaned_worktrees,
        interrupt,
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

    let (post_out, post_ms) = evaluate_commit_in_detached_worktree_with_interrupt(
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
        effective_candidate,
        opts.timeout_secs,
        cleaned_worktrees,
        interrupt,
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
        measure_candidate_spec_footprint_from_bytes(&opts.candidate, rule_file_bytes);
    let footprint =
        build_maintenance_footprint(spec_lines, spec_bytes, pre_ms, post_ms, opts.detector_kind)?;

    let summary_text = format!(
        "{} candidate_digest={candidate_digest}",
        format_backtest_summary_text(
            opts.detector_kind,
            rule_id,
            &opts.fix_commit,
            pre_fix_caught,
            post_fix_false_positives,
            footprint,
        ),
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

pub(crate) fn execute_babl_f_backtest_with_ports_and_interrupt(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    interrupt: Option<&AtomicBool>,
) -> Result<BablFBacktestOutput, RunnerError> {
    execute_babl_f_backtest_with_programs_and_interrupt(
        opts,
        runner,
        clock,
        temp_id,
        BacktestRuntimeBins::DEFAULT,
        interrupt,
    )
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
    execute_babl_f_backtest_with_ports_and_interrupt(opts, runner, clock, temp_id, None)
}

fn check_ratified_candidate_for_burndown(
    log: &SignalLog,
    rule_prefix: &str,
    rule_id: &RuleId,
    derived_rule_id: &RuleId,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
    rule_file_bytes: Option<&[u8]>,
) -> Result<RatifiedCandidateCheck, RunnerError> {
    let check =
        verify_ratified_rule_candidate(log, rule_prefix, rule_id, kind, candidate, rule_file_bytes);
    match check {
        RatifiedCandidateCheck::Verified | RatifiedCandidateCheck::UnverifiedExplicitRuleId => {
            Ok(check)
        }
        RatifiedCandidateCheck::LegacyUnhashedRuleId => Err(backtest_err(
            "burndown",
            format!(
                "sandboxed burn-down refused: rule `{}` was accepted under a legacy unhashed rule id without a candidate digest; a person must decide on `{}` again before burn-down",
                rule_id.as_str(),
                derived_rule_id.as_str(),
            ),
        )),
        RatifiedCandidateCheck::CandidateMismatch => Err(backtest_err(
            "burndown",
            format!(
                "sandboxed burn-down refused: rule `{}` was accepted for a different candidate than `[{}] {}` (expected `{}`); a person must decide on the current candidate again before burn-down",
                rule_id.as_str(),
                kind.as_str(),
                candidate.as_str(),
                derived_rule_id.as_str(),
            ),
        )),
    }
}

fn format_unratified_rule_refusal(
    rule_id: &RuleId,
    latest_proposal: Option<(EventId, ClaimStatus)>,
) -> String {
    match (classify_unratified_rule_guidance(latest_proposal.map(|(_, s)| s)), latest_proposal) {
        (UnratifiedRuleGuidance::DecideExistingProposal, Some((prop_id, status))) => format!(
            "sandboxed burn-down refused by gate `unratified_rule` for rule `{}`: proposal `{prop_id}` for `{}` is `{}`; accept it with `sym babl-f decide --target {prop_id} --verdict accept` before burn-down",
            rule_id.as_str(),
            rule_id.as_str(),
            status.as_str(),
        ),
        (UnratifiedRuleGuidance::ReproposeAfterTerminal, Some((prop_id, status))) => format!(
            "sandboxed burn-down refused by gate `unratified_rule` for rule `{}`: latest proposal `{prop_id}` for `{}` is `{}`; run a clean backtest, then `sym babl-f propose --record`, and accept the new proposal with `sym babl-f decide`",
            rule_id.as_str(),
            rule_id.as_str(),
            status.as_str(),
        ),
        _ => format!(
            "sandboxed burn-down refused by gate `unratified_rule` for rule `{}`: no proposal for `{}` is recorded yet; run `sym babl-f propose --record` first and accept it with `sym babl-f decide`",
            rule_id.as_str(),
            rule_id.as_str(),
        ),
    }
}

fn resolve_burndown_plan<'a>(
    log: &SignalLog,
    rule_prefix: &str,
    rule_id: &RuleId,
    derived_rule_id: &RuleId,
    rule_file_bytes: Option<&[u8]>,
    opts: &'a BablFBacktestOptions,
) -> Result<VerifiedBurndownPlan<'a>, RunnerError> {
    let draft_branch = opts.draft_branch.as_ref().map(DraftBranchName::as_str);
    let gate_status = evaluate_burndown_gate(log, rule_id, opts.burndown_mode, draft_branch);
    match (opts.burndown_mode, gate_status, draft_branch) {
        (BurndownMode::Disabled, _, _) => Ok(VerifiedBurndownPlan::Disabled),
        (BurndownMode::QueuePlanTask, BurndownGateStatus::Permitted, _) => {
            let candidate_check = check_ratified_candidate_for_burndown(
                log,
                rule_prefix,
                rule_id,
                derived_rule_id,
                opts.detector_kind,
                &opts.candidate,
                rule_file_bytes,
            )?;
            let plan_file = resolve_backtest_plan_file(&opts.repo_path, opts.plan_file.as_ref())?;
            Ok(VerifiedBurndownPlan::QueuePlanTask { plan_file, candidate_check })
        }
        (BurndownMode::DraftBranch, BurndownGateStatus::Permitted, Some(branch)) => {
            let candidate_check = check_ratified_candidate_for_burndown(
                log,
                rule_prefix,
                rule_id,
                derived_rule_id,
                opts.detector_kind,
                &opts.candidate,
                rule_file_bytes,
            )?;
            let tool = resolve_draft_autofix_tool(
                opts.detector_kind,
                &opts.candidate,
                opts.autofix_tool,
                rule_file_bytes,
            )?;
            Ok(VerifiedBurndownPlan::DraftBranch { branch, tool, candidate_check })
        }
        (_, BurndownGateStatus::UnratifiedRule, _)
            if rule_id == derived_rule_id
                && is_rule_str_accepted(
                    log,
                    &legacy_unhashed_rule_str(rule_prefix, opts.detector_kind, &opts.candidate),
                ) =>
        {
            Err(backtest_err(
                "burndown",
                format!(
                    "sandboxed burn-down refused: rule `{}` was accepted under a legacy unhashed rule id without a candidate digest; a person must decide on `{}` again before burn-down",
                    legacy_unhashed_rule_str(rule_prefix, opts.detector_kind, &opts.candidate),
                    derived_rule_id.as_str(),
                ),
            ))
        }
        (_, BurndownGateStatus::UnratifiedRule, _) => Err(backtest_err(
            "burndown",
            format_unratified_rule_refusal(rule_id, latest_rule_proposal(log, rule_id)),
        )),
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

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper executing the already-verified burn-down plan"
)]
fn execute_verified_burndown(
    plan: VerifiedBurndownPlan<'_>,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    programs: &BacktestPrograms,
    opts: &BablFBacktestOptions,
    effective_candidate: &CandidateSpec,
    rule_id: &RuleId,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    cleaned_worktrees: &mut u32,
    interrupt: Option<&AtomicBool>,
) -> Result<(BurndownReport, Option<(String, GitOid)>), RunnerError> {
    match plan {
        VerifiedBurndownPlan::Disabled => Ok((
            BurndownReport {
                mode: BurndownMode::Disabled,
                gate_status: BurndownGateStatus::Disabled,
                candidate_check: None,
                autofix_tool: None,
                plan_file: None,
                queued_task_id: None,
                draft_branch: None,
                changed_files: Vec::new(),
            },
            None,
        )),
        VerifiedBurndownPlan::QueuePlanTask { plan_file, candidate_check } => {
            let mut report = execute_queue_plan_task_burndown(
                runner, programs, opts, &plan_file, rule_id, interrupt,
            )?;
            report.candidate_check = Some(candidate_check);
            Ok((report, None))
        }
        VerifiedBurndownPlan::DraftBranch { branch, tool, candidate_check } => {
            let (mut report, created_draft) = execute_draft_branch_burndown_with_staged_rule(
                runner,
                clock,
                temp_id,
                programs,
                opts,
                rule_id,
                tool,
                effective_candidate,
                scratch_dir,
                target_dir,
                branch,
                cleaned_worktrees,
                interrupt,
            )?;
            report.candidate_check = Some(candidate_check);
            Ok((report, created_draft))
        }
    }
}

fn stage_required_rule_file(
    resolved_content: &ResolvedCandidateContent,
    scratch_dir: &Path,
    fix_commit: &GitOid,
    temp_id: &dyn TempIdPort,
) -> Result<Option<StagedRuleFile>, RunnerError> {
    match resolved_content.required_rule_bytes() {
        Some(bytes) => prepare_staged_rule_file(scratch_dir, fix_commit, temp_id, bytes).map(Some),
        None => Ok(None),
    }
}

fn resolve_backtest_signal_log(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<(Option<CommonGitDir>, SignalLogPath), RunnerError> {
    if let Some(explicit) = &opts.signal_log {
        return Ok((None, explicit.clone()));
    }
    let common = resolve_common_git_dir_with_interrupt(
        runner,
        &opts.repo_path,
        opts.timeout_secs,
        interrupt,
    )?;
    let log = default_signal_log_path(&common)?;
    Ok((Some(common), log))
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing locked signal-log admission, verified burn-down, and final durable append"
)]
fn persist_backtest_and_burndown<'a>(
    opts: &'a BablFBacktestOptions,
    signal_log: SignalLogPath,
    parent_commit: GitOid,
    rule_id: RuleId,
    effective_candidate: &CandidateSpec,
    eval: EvaluatedBacktest,
    scratch_dir: &Path,
    target_dir: &WorkingDir,
    programs: &BacktestPrograms,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    cleaned_worktrees: &mut u32,
    interrupt: Option<&AtomicBool>,
    resolve_plan: &dyn Fn(&SignalLog, &RuleId) -> Result<VerifiedBurndownPlan<'a>, RunnerError>,
) -> Result<BablFBacktestOutput, RunnerError> {
    check_optional_interrupt(interrupt)?;
    let mut locked = LockedBablSignalLog::open(
        Path::new(signal_log.as_str()),
        opts.burndown_mode == BurndownMode::Disabled,
        LockedSignalLogOps::BABL_F,
    )?;
    let burndown_plan = resolve_plan(locked.log(), &rule_id)?;
    let (log_mut, heads_mut) = locked.parts_mut();
    let (event_id, encoded) =
        admit_and_encode_backtest_event(log_mut, heads_mut, eval.event.clone())?;
    let (burndown, created_draft) = execute_verified_burndown(
        burndown_plan,
        runner,
        clock,
        temp_id,
        programs,
        opts,
        effective_candidate,
        &rule_id,
        scratch_dir,
        target_dir,
        cleaned_worktrees,
        interrupt,
    )?;
    if let Err(err) = locked.append_lines_if_not_interrupted(&[encoded.as_str()], interrupt) {
        if let Some((ref branch, ref oid)) = created_draft {
            rollback_created_draft_branch(runner, &opts.repo_path, branch, oid, opts.timeout_secs);
        }
        return Err(err);
    }
    drop(locked);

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
        cleaned_worktrees: *cleaned_worktrees,
        burndown,
        event: eval.event,
    })
}

fn execute_babl_f_backtest_with_programs_and_interrupt(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    bins: BacktestRuntimeBins<'_>,
    interrupt: Option<&AtomicBool>,
) -> Result<BablFBacktestOutput, RunnerError> {
    check_optional_interrupt(interrupt)?;
    let programs = BacktestPrograms::try_new(bins)?;
    let resolved_content =
        resolve_candidate_content(&opts.repo_path, opts.detector_kind, &opts.candidate)?;
    let rule_file_bytes = resolved_content.as_bytes();
    let (common_git_dir, signal_log) = resolve_backtest_signal_log(opts, runner, interrupt)?;
    let (preflight_log, _) = load_or_empty_signal_log(&signal_log)?;
    let candidate_digest =
        candidate_short_digest_hex(opts.detector_kind, &opts.candidate, rule_file_bytes);
    let derived_rule_id = derive_default_rule_id_with_content(
        bins.rule_prefix,
        opts.detector_kind,
        &opts.candidate,
        rule_file_bytes,
    )?;
    let rule_id = opts.rule_id.clone().unwrap_or_else(|| derived_rule_id.clone());

    let resolve_plan = |log: &SignalLog, rid: &RuleId| {
        resolve_burndown_plan(log, bins.rule_prefix, rid, &derived_rule_id, rule_file_bytes, opts)
    };
    let _preflight_burndown = resolve_plan(&preflight_log, &rule_id)?;

    let parent_commit = resolve_parent_commit_oid(
        runner,
        &opts.repo_path,
        &opts.fix_commit,
        opts.timeout_secs,
        interrupt,
    )?;
    let scratch_dir =
        resolve_backtest_scratch_dir(opts, common_git_dir.as_ref(), runner, temp_id, interrupt)?;
    let (target_path, target_dir) =
        prepare_isolated_target_dir(&scratch_dir, &opts.fix_commit, temp_id)?;

    let mut staged_rule_dir: Option<PathBuf> = None;
    let mut cleaned_worktrees = 0u32;
    let eval_res = (|| {
        let staged_rule =
            stage_required_rule_file(&resolved_content, &scratch_dir, &opts.fix_commit, temp_id)?;
        staged_rule_dir = staged_rule.as_ref().map(|staged| staged.stage_dir.clone());
        let effective_candidate =
            staged_rule.as_ref().map_or(&opts.candidate, |staged| &staged.rule_spec);

        let eval = run_pre_and_post_backtest(
            opts,
            effective_candidate,
            rule_file_bytes,
            &rule_id,
            &candidate_digest,
            &parent_commit,
            &scratch_dir,
            &target_dir,
            &programs,
            runner,
            clock,
            temp_id,
            &mut cleaned_worktrees,
            interrupt,
        )?;
        persist_backtest_and_burndown(
            opts,
            signal_log,
            parent_commit,
            rule_id,
            effective_candidate,
            eval,
            &scratch_dir,
            &target_dir,
            &programs,
            runner,
            clock,
            temp_id,
            &mut cleaned_worktrees,
            interrupt,
            &resolve_plan,
        )
    })();

    if let Some(stage_dir) = &staged_rule_dir {
        drop(fs::remove_dir_all(stage_dir));
    }
    drop(fs::remove_dir_all(&target_path));
    eval_res
}

/// Execute `sym babl-f backtest` with explicitly injected executable names.
///
/// # Errors
///
/// Returns [`RunnerError`] if program resolution, candidate rule-file resolution
/// or staging, worktree evaluation, signal persistence, or burn-down gating fails.
pub fn execute_babl_f_backtest_with_programs(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    bins: BacktestRuntimeBins<'_>,
) -> Result<BablFBacktestOutput, RunnerError> {
    execute_babl_f_backtest_with_programs_and_interrupt(opts, runner, clock, temp_id, bins, None)
}
