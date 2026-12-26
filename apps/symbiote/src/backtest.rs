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

use std::fs;
use std::path::{Path, PathBuf};

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessOutput,
    ProcessRunner, ProgramName, SharedBuildCacheMode, WorkingDir,
};
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, FootprintBytes,
    FootprintLines, FootprintRuntimeMs, GitOid, LinkedTags, MaintenanceFootprint, RuleId,
    SignalEvent, SignalLog, SignalSummary, WorkStratum, build_backtest_signal_event,
    check_backtest_verdict, evaluate_burndown_gate, format_backtest_summary_text,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_runtime::{ClockPort, TempIdPort, encode_babl_signal_record};

use crate::babl_f::{
    BABLF_BACKTEST_PRODUCER_ID, ProducerHeads, append_line_durably, decode_babl_f_signal_log_str,
    next_producer_event_id,
};
use crate::cli::{OutputFormat, PlanPath};
use crate::review::SignalLogPath;
use crate::session::AppError;
use crate::watch::{
    WatchRepoPath, WatchScratchDir, resolve_signal_log_path, run_git_command_with_program,
};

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

fn backtest_err(field: &'static str, detail: impl Into<String>) -> AppError {
    AppError::InvalidConfig { field, detail: detail.into() }
}

/// Injectable executable names and rule prefix for deterministic test coverage of
/// program resolution and default rule-id derivation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BacktestRuntimeBins<'a> {
    pub cargo: &'a str,
    pub ast_grep: &'a str,
    pub dag_chart: &'a str,
    pub rule_prefix: &'a str,
}

impl BacktestRuntimeBins<'static> {
    pub(crate) const DEFAULT: Self = Self {
        cargo: "cargo",
        ast_grep: "ast-grep",
        dag_chart: "dag-chart",
        rule_prefix: "backtest",
    };
}

/// Validated executable names resolved once at entry for a backtest invocation.
#[derive(Debug, Clone)]
pub(crate) struct BacktestPrograms {
    cargo: ProgramName,
    ast_grep: ProgramName,
    dag_chart: ProgramName,
}

impl BacktestPrograms {
    pub(crate) fn try_new(bins: BacktestRuntimeBins<'_>) -> Result<Self, AppError> {
        let cargo = ProgramName::try_new(bins.cargo.to_owned())
            .map_err(|err| backtest_err("program", err.to_string()))?;
        let ast_grep = ProgramName::try_new(bins.ast_grep.to_owned())
            .map_err(|err| backtest_err("program", err.to_string()))?;
        let dag_chart = ProgramName::try_new(bins.dag_chart.to_owned())
            .map_err(|err| backtest_err("program", err.to_string()))?;
        Ok(Self { cargo, ast_grep, dag_chart })
    }
}

pub(crate) fn parse_backtest_working_dir(raw: String) -> Result<WorkingDir, AppError> {
    WorkingDir::try_new(raw).map_err(|err| backtest_err("working_dir", err.to_string()))
}

pub(crate) fn parse_backtest_repo_path(raw: String) -> Result<WatchRepoPath, AppError> {
    WatchRepoPath::try_new(raw).map_err(|err| backtest_err("repo", err.to_string()))
}

pub(crate) fn parse_backtest_rule_id(raw: String) -> Result<RuleId, AppError> {
    RuleId::try_new(raw).map_err(|err| backtest_err("rule_id", err.to_string()))
}

pub(crate) fn parse_backtest_summary(raw: String) -> Result<SignalSummary, AppError> {
    SignalSummary::try_new(raw).map_err(|err| backtest_err("summary", err.to_string()))
}

pub(crate) fn admit_and_encode_backtest_event(
    log: &mut SignalLog,
    heads: &mut ProducerHeads,
    event: SignalEvent,
) -> Result<(EventId, String), AppError> {
    let event_id = next_producer_event_id(heads, BABLF_BACKTEST_PRODUCER_ID)?;
    let accepted = log
        .admit(event_id, event)
        .map_err(|refusal| backtest_err("backtest", format!("refused: {refusal:?}")))?;
    let encoded = encode_babl_signal_record(&accepted);
    let admitted_id = accepted.id();
    let _ = heads.insert(*admitted_id.producer(), (*admitted_id.seq(), admitted_id));
    Ok((admitted_id, encoded))
}

pub(crate) fn clamp_finding_count(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

pub(crate) fn default_autofix_tool_for(kind: CandidateDetectorKind) -> AutofixToolKind {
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

pub(crate) fn derive_default_rule_id_with_prefix(
    prefix: &str,
    kind: CandidateDetectorKind,
    candidate: &CandidateSpec,
) -> Result<RuleId, AppError> {
    let slug = slugify_ascii_token(candidate.as_str(), 80);
    parse_backtest_rule_id(format!("{prefix}:{}:{slug}", kind.as_str()))
}

pub(crate) fn derive_burndown_task_id(rule_id: &RuleId) -> String {
    let slug = slugify_ascii_token(rule_id.as_str(), 48).to_ascii_uppercase();
    format!("T-BURNDOWN-{slug}")
}

pub(crate) fn measure_candidate_spec_footprint(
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

pub(crate) fn build_maintenance_footprint(
    spec_lines: usize,
    spec_bytes: usize,
    pre_ms: u64,
    post_ms: u64,
    kind: CandidateDetectorKind,
) -> Result<MaintenanceFootprint, AppError> {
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

pub(crate) fn count_detector_findings(stdout: &str, stderr: &str, exit_success: bool) -> u32 {
    if exit_success {
        return 0;
    }
    let primary = if stdout.trim_ascii().is_empty() { stderr } else { stdout };
    let non_empty = primary.lines().filter(|line| !line.trim_ascii().is_empty()).count();
    clamp_finding_count(non_empty.max(1))
}

pub(crate) fn extract_catch_witness(
    stdout: &str,
    stderr: &str,
    exit_success: bool,
) -> Option<String> {
    if exit_success {
        return None;
    }
    let primary = if stderr.trim_ascii().is_empty() { stdout } else { stderr };
    let first_line = primary
        .lines()
        .map(str::trim_ascii)
        .find(|line| !line.is_empty())
        .unwrap_or("detector exited with non-zero status");
    let sanitized: String = first_line.chars().filter(|ch| !ch.is_control()).take(256).collect();
    Some(sanitized)
}

fn is_yaml_rule_path(spec: &str) -> bool {
    Path::new(spec)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml"))
}

pub(crate) fn detector_command_spec(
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

pub(crate) fn autofix_command_spec(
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

fn load_or_empty_signal_log(path: &SignalLogPath) -> Result<(SignalLog, ProducerHeads), AppError> {
    let p = Path::new(path.as_str());
    if !p.exists() {
        return Ok((SignalLog::new(EventCapacity::MAX, EventCapacity::MAX), ProducerHeads::new()));
    }
    let content = fs::read_to_string(p).map_err(|err| AppError::Io {
        operation: "read babl-f backtest signal log",
        detail: err.to_string(),
    })?;
    decode_babl_f_signal_log_str(&content)
}

fn create_dir_checked(path: &Path, operation: &'static str) -> Result<(), AppError> {
    fs::create_dir_all(path).map_err(|err| AppError::Io { operation, detail: err.to_string() })
}

fn resolve_backtest_scratch_dir(
    opts: &BablFBacktestOptions,
    temp_id: &dyn TempIdPort,
) -> Result<PathBuf, AppError> {
    let path = match &opts.scratch_dir {
        Some(dir) => PathBuf::from(dir.as_str()),
        None => temp_id.temp_dir().join("symbiote-backtest"),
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
) -> Result<GitOid, AppError> {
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
) -> Result<(ProcessOutput, u64), AppError> {
    let env_policy = ChildEnvPolicy::minimal()
        .with_build_cache(SharedBuildCacheMode::SharedTargetDir(target_dir.clone()));
    let started = clock.now();
    let result = runner.run_with_env_policy(spec, &env_policy, Some(timeout), None, None);
    let elapsed_ms = clock.now().saturating_duration_since(started);
    let output = result
        .map_err(|err| AppError::Io {
            operation: "run backtest command",
            detail: format!("{err:?}"),
        })?
        .ok_or_else(|| AppError::Io {
            operation: "run backtest command",
            detail: "command returned without captured output".to_owned(),
        })?;
    Ok((output, elapsed_ms))
}

pub(crate) fn prepare_isolated_target_dir(
    scratch_dir: &Path,
    fix_commit: &GitOid,
    temp_id: &dyn TempIdPort,
) -> Result<(PathBuf, WorkingDir), AppError> {
    let short_oid = &fix_commit.as_str()[..12];
    let target_suffix = format!("{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let target_path = scratch_dir.join(format!("{BACKTEST_TARGET_PREFIX}{target_suffix}"));
    let target_dir = parse_backtest_working_dir(target_path.to_string_lossy().into_owned())?;
    create_dir_checked(&target_path, "create isolated backtest target directory")?;
    Ok((target_path, target_dir))
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing detached worktree pin, detector execution, and guaranteed cleanup"
)]
pub(crate) fn evaluate_commit_in_detached_worktree(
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
) -> Result<(ProcessOutput, u64), AppError> {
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

fn parse_porcelain_changed_files(stdout: &str) -> Vec<String> {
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
) -> Result<BurndownReport, AppError> {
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
    let output = runner.run_with_timeout(&spec, opts.timeout_secs).map_err(|err| AppError::Io {
        operation: "run dag-chart burn-down task queue",
        detail: err.to_string(),
    })?;
    if !output.exit.is_success() {
        return Err(AppError::Io {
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

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing isolated draft branch worktree creation, autofix execution, and unconditional cleanup"
)]
pub(crate) fn execute_draft_branch_burndown(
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
) -> Result<BurndownReport, AppError> {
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
            return Err(AppError::Io {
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

pub(crate) fn build_backtest_event_from_summary(
    opts: &BablFBacktestOptions,
    rule_id: &RuleId,
    pre_fix_caught: bool,
    post_fix_false_positives: u32,
    summary_text: String,
) -> Result<SignalEvent, AppError> {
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
) -> Result<EvaluatedBacktest, AppError> {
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

    let pre_fix_caught = !pre_out.exit.is_success();
    let pre_fix_witness =
        extract_catch_witness(&pre_out.stdout, &pre_out.stderr, pre_out.exit.is_success());
    let post_fix_false_positives =
        count_detector_findings(&post_out.stdout, &post_out.stderr, post_out.exit.is_success());
    let verdict = check_backtest_verdict(pre_fix_caught, post_fix_false_positives);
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
/// Returns [`AppError`] fail-closed if `--signal-log` decoding fails, burn-down
/// authorization fails (`UnratifiedRule` or `ProtectedBranchForbidden`), parent
/// commit resolution fails, worktree creation or detector execution fails, or
/// durable log persistence fails. Every temporary worktree and isolated target
/// directory is cleaned up before returning.
pub fn execute_babl_f_backtest_with_ports(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
) -> Result<BablFBacktestOutput, AppError> {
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
) -> Result<VerifiedBurndownPlan<'a>, AppError> {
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

pub(crate) fn execute_babl_f_backtest_with_programs(
    opts: &BablFBacktestOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    bins: BacktestRuntimeBins<'_>,
) -> Result<BablFBacktestOutput, AppError> {
    let programs = BacktestPrograms::try_new(bins)?;
    let signal_log = resolve_signal_log_path(
        opts.signal_log.as_ref(),
        runner,
        &opts.repo_path,
        opts.timeout_secs,
    )?;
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
    let scratch_dir = resolve_backtest_scratch_dir(opts, temp_id)?;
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
