//! Strict fast-forward GitHub pull request merger for `cargo xtask pr merge`.
//!
//! Verifies all GitHub PR state, review, review-thread resolution, mergeability,
//! status-check, branch-rule, exact-SHA, and Git fast-forward ancestry invariants
//! fail-closed before pushing the exact PR head commit SHA onto the target base
//! branch without rewriting commits or triggering duplicate CI builds.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex_lite::Regex;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::domain::{
    AncestorCheckRunDecision, CheckRunOutcomeClass, CheckRunRole, FullGitSha, GateKind,
    GitBranchName, GitRemoteName, HeadCheckRunDecision, HeadCheckScope, PrMergeStateStatus,
    PrMergeableState, PrReviewDecision, PrState, PullRequestNumber, QueuePlace, RepoSlug, TaskId,
    classify_check_run_outcome, classify_check_run_role, decide_ancestor_check_run,
    decide_head_check_run,
};
use crate::merge_line::{
    BuildState, LineObservation, LineParent, LinePull, LineStep, QueuedMerge, TakeOutReason,
    next_steps,
};
use crate::runner::NullStdinCommand;

const DEFAULT_REMOTE: &str = "origin";

const PR_VIEW_JSON_FIELDS: &str = "number,url,state,isDraft,isCrossRepository,baseRefName,headRefName,headRefOid,mergeable,mergeStateStatus,reviewDecision,statusCheckRollup";

const REVIEW_THREADS_GRAPHQL_QUERY: &str = "query($owner:String!,$repo:String!,$pr:Int!,$cursor:String){repository(owner:$owner,name:$repo){pullRequest(number:$pr){reviewThreads(first:100,after:$cursor){totalCount pageInfo{hasNextPage endCursor} nodes{id isResolved isOutdated path line}}}}}";

macro_rules! merge_pr_usage_line_main {
    () => {
        "pr merge <PR> [--base <BRANCH>] [--remote <REMOTE>] [--dry-run]"
    };
}

macro_rules! merge_pr_usage_line_show {
    () => {
        "pr merge --show-line [--base <BRANCH>] [--remote <REMOTE>]"
    };
}

macro_rules! merge_pr_usage_line_prepare {
    () => {
        "pr merge --prepare <TARGET_SHA> <FEATURE_SHA> <HEAD_BRANCH> --task <TASK_ID> [--target-label <LABEL>]"
    };
}

pub(crate) const USAGE_LINES: &[&str] =
    &[merge_pr_usage_line_main!(), merge_pr_usage_line_show!(), merge_pr_usage_line_prepare!()];

const USAGE_HINT: &str = concat!(
    "usage: cargo xtask ",
    merge_pr_usage_line_main!(),
    " | cargo xtask ",
    merge_pr_usage_line_show!(),
    " | cargo xtask ",
    merge_pr_usage_line_prepare!(),
);

// Anchored GitHub remote URL parser for HTTPS, HTTP, SSH (including GitHub's
// documented `ssh.github.com:443` endpoint), and SCP-style URLs. Userinfo
// usernames allow up to 256 characters (accommodating 93-character fine-grained
// GitHub PATs passed as usernames), and passwords accept only RFC 3986 safe
// token characters (excluding `?`, `#`, `/`, `@`, and whitespace) so authority
// confusion is impossible.
static GITHUB_REMOTE_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"^(?:https?://(?:[A-Za-z0-9._-]{1,256}(?::[A-Za-z0-9._~%+-]{1,256})?@)?github\.com(?::[0-9]{1,5})?/|ssh://(?:[A-Za-z0-9._-]{1,256}@)?(?:github\.com(?::[0-9]{1,5})?|ssh\.github\.com:443)/|git@github\.com:)([A-Za-z0-9_./-]{3,256})$",
    )
    .expect("GITHUB_REMOTE_URL_RE must compile")
});

// Intentionally unanchored matcher for embedded URLs inside multi-line command
// output (such as Git stderr password prompts) so embedded userinfo, queries,
// and fragments are redacted before formatting error messages.
static EMBEDDED_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r#"[A-Za-z][A-Za-z0-9+.-]{0,31}://[^\s'"`<>]+"#)
        .expect("EMBEDDED_URL_RE must compile")
});

/// Parsed arguments for `cargo xtask pr merge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergePrArgs {
    pub(crate) pr_number: PullRequestNumber,
    pub(crate) expected_base: Option<GitBranchName>,
    pub(crate) remote: GitRemoteName,
    pub(crate) dry_run: bool,
}

/// Captured stdout, stderr, and exit status from an external `git` or `gh` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub(crate) status_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl CommandOutput {
    #[must_use]
    pub(crate) const fn success(&self) -> bool {
        matches!(self.status_code, Some(0))
    }
}

/// Testable command-execution seam for `git` and `gh` invocations.
pub(crate) trait CommandRunner {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String>;

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, String>;

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String>;
}

pub(crate) struct SystemCommandRunner {
    gate: GateKind,
}

impl SystemCommandRunner {
    #[must_use]
    pub(crate) const fn new(gate: GateKind) -> Self {
        Self { gate }
    }

    fn run_inner(
        &self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        let mut cmd = NullStdinCommand::new(program, self.gate)
            .args(args)
            .current_dir(cwd)
            .env_remove("CARGO_TARGET_DIR")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_GRAFT_FILE", "/dev/null");
        for (key, value) in envs {
            cmd = cmd.env(key, value);
        }
        let output =
            cmd.run_output_with_timeout(&format!("failed to spawn `{program}`"), timeout)?;
        Ok(CommandOutput {
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        self.run_inner(program, args, cwd, self.gate.timeout().as_duration(), &[])
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.run_inner(program, args, cwd, timeout, &[])
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        self.run_inner(program, args, cwd, self.gate.timeout().as_duration(), envs)
    }
}

/// Normalized status check entry from GitHub `statusCheckRollup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StatusCheck {
    CheckRun { name: String, status: String, conclusion: String },
    StatusContext { context: String, state: String },
}

/// Validated GitHub pull request snapshot returned by `gh pr view`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PullRequestSnapshot {
    pub(crate) number: PullRequestNumber,
    pub(crate) url: String,
    pub(crate) state: PrState,
    pub(crate) is_draft: bool,
    pub(crate) is_cross_repository: bool,
    pub(crate) base_ref_name: GitBranchName,
    pub(crate) head_ref_name: GitBranchName,
    pub(crate) head_ref_oid: FullGitSha,
    pub(crate) mergeable: PrMergeableState,
    pub(crate) merge_state_status: PrMergeStateStatus,
    pub(crate) review_decision: Option<PrReviewDecision>,
    pub(crate) status_checks: Vec<StatusCheck>,
}

/// Outcome of validating recorded CI checks on one ancestor commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AncestorCheckOutcome {
    /// At least one non-helper check run or status context succeeded on this commit.
    Green,
    /// Checks were recorded, but only skipped ones and fail-fast helpers.
    NoPassingGate,
    /// Zero check runs and zero status contexts were recorded on this commit.
    ZeroChecks,
}

/// Summary of ancestor commit build checks verified across `old_base` and `old_base..HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AncestorVerificationSummary {
    /// Total ancestor commits inspected (`old_base` plus non-HEAD commits in `old_base..HEAD`).
    pub(crate) checked: usize,
    /// Ancestor commits with at least one actual successful non-helper check run or status context.
    pub(crate) green: usize,
    /// Ancestor commits with recorded checks, but without a passing verification gate.
    pub(crate) no_passing_gate: usize,
    /// Ancestor commits that had zero recorded check runs and zero status contexts.
    pub(crate) zero_check: usize,
}

/// One linked worktree that is now merged and removable after a live `pr merge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemovableMergedWorktree {
    pub(crate) path: PathBuf,
    pub(crate) target_bytes: u64,
}

/// Local cleanup candidates discovered fail-softly after a successful live `pr merge`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct PostMergeCleanupReport {
    pub(crate) removable_branch: Option<GitBranchName>,
    pub(crate) removable_worktrees: Vec<RemovableMergedWorktree>,
}

/// Verified outcome of a `cargo xtask pr merge` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergePrOutcome {
    pub(crate) pr_number: PullRequestNumber,
    pub(crate) pr_url: String,
    pub(crate) remote: GitRemoteName,
    pub(crate) base_branch: GitBranchName,
    pub(crate) head_branch: GitBranchName,
    pub(crate) old_base_sha: FullGitSha,
    pub(crate) new_head_sha: FullGitSha,
    pub(crate) passed_checks: usize,
    pub(crate) required_checks: usize,
    pub(crate) resolved_review_threads: usize,
    pub(crate) ancestor_summary: AncestorVerificationSummary,
    pub(crate) is_cross_repository: bool,
    pub(crate) dry_run: bool,
    pub(crate) local_branch_fast_forwarded: bool,
    pub(crate) cleanup_report: PostMergeCleanupReport,
}

#[derive(Debug, Deserialize)]
struct RawReviewThreadsResponse {
    #[serde(default)]
    data: Option<RawReviewThreadsData>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RawReviewThreadsData {
    repository: Option<RawReviewThreadsRepository>,
}

#[derive(Debug, Deserialize)]
struct RawReviewThreadsRepository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<RawReviewThreadsPullRequest>,
}

#[derive(Debug, Deserialize)]
struct RawReviewThreadsPullRequest {
    #[serde(rename = "reviewThreads")]
    review_threads: Option<RawReviewThreadsConnection>,
}

#[derive(Debug, Deserialize)]
struct RawReviewThreadsConnection {
    #[serde(rename = "totalCount")]
    total_count: usize,
    #[serde(rename = "pageInfo")]
    page_info: RawGraphQlPageInfo,
    nodes: Vec<Option<RawReviewThreadNode>>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlPageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawReviewThreadNode {
    id: String,
    #[serde(rename = "isResolved")]
    is_resolved: bool,
    #[serde(rename = "isOutdated", default)]
    is_outdated: bool,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    number: u32,
    url: String,
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    #[serde(rename = "isCrossRepository")]
    is_cross_repository: bool,
    #[serde(rename = "baseRefName")]
    base_ref_name: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    mergeable: String,
    #[serde(rename = "mergeStateStatus")]
    merge_state_status: String,
    #[serde(rename = "reviewDecision", default)]
    review_decision: String,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Vec<RawStatusCheck>,
}

#[derive(Debug, Deserialize)]
struct RawStatusCheck {
    #[serde(rename = "__typename", default)]
    typename: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    state: String,
}

#[derive(Debug, Deserialize)]
struct RawBranchRule {
    #[serde(rename = "type")]
    rule_type: String,
    #[serde(default)]
    parameters: Option<RawRuleParameters>,
}

#[derive(Debug, Deserialize)]
struct RawRuleParameters {
    #[serde(default)]
    required_status_checks: Vec<RawRequiredStatusCheck>,
}

#[derive(Debug, Deserialize)]
struct RawRequiredStatusCheck {
    context: String,
}

#[derive(Debug, Deserialize)]
struct RawCommitCheckRuns {
    #[serde(default)]
    total_count: Option<usize>,
    check_runs: Vec<RawCommitCheckRun>,
}

#[derive(Debug, Deserialize)]
struct RawCommitCheckRun {
    #[serde(default)]
    id: Option<u64>,
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCommitCombinedStatus {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    total_count: Option<usize>,
    statuses: Vec<RawCommitStatus>,
}

#[derive(Debug, Deserialize)]
struct RawCommitStatus {
    context: String,
    state: String,
}

/// Entrypoint for `cargo xtask pr merge <PR> [--base <BRANCH>] [--remote <REMOTE>] [--dry-run]`
/// or `cargo xtask pr merge --show-line [--base <BRANCH>] [--remote <REMOTE>]`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut runner = SystemCommandRunner::new(GateKind::NetworkHelper);
    run_and_print(repo_root, extra_args, &mut runner)
}

pub(crate) fn run_and_print(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    if extra_args.first().map(String::as_str) == Some("--show-line") {
        let (base, remote) = parse_show_line_args(&extra_args[1..])?;
        print!("{}", show_merge_line(runner, repo_root, &base, &remote)?);
        return Ok(());
    }
    if extra_args.first().map(String::as_str) == Some("--prepare") {
        let req = parse_prepare_args(&extra_args[1..])?;
        let outcome = prepare_integration_candidate(runner, repo_root, &req)?;
        match outcome {
            PrepareCandidateOutcome::FeatureAlreadyContainsTarget { candidate_sha } => {
                verify_minimal_dag_merge_topology(
                    runner,
                    repo_root,
                    &req.target_label,
                    &req.target_sha,
                    &candidate_sha,
                )?;
                println!(
                    "pr merge --prepare: feature head `{candidate_sha}` already contains `{}`",
                    req.target_sha
                );
                return Ok(());
            }
            PrepareCandidateOutcome::TargetAlreadyContainsFeature { target_sha } => {
                println!(
                    "pr merge --prepare: target `{target_sha}` already contains `{}`; no merge commit needed",
                    req.feature_head_sha
                );
                return Ok(());
            }
            PrepareCandidateOutcome::MergeCommitCreated { candidate_sha } => {
                verify_minimal_dag_merge_topology(
                    runner,
                    repo_root,
                    &req.target_label,
                    &req.target_sha,
                    &candidate_sha,
                )?;
                println!(
                    "pr merge --prepare: created integration merge `{candidate_sha}` ([{}, {}])",
                    req.target_sha, req.feature_head_sha
                );
                return Ok(());
            }
            PrepareCandidateOutcome::Conflict { conflicting_files } => {
                return Err(format!(
                    "pr merge --prepare: conflict merging `{}` onto `{}` in file(s): {}",
                    req.feature_head_sha,
                    req.target_sha,
                    conflicting_files.join(", "),
                ));
            }
        }
    }
    let outcome = run_with_runner(repo_root, extra_args, runner)?;
    print!("{}", format_outcome(&outcome));
    Ok(())
}

fn parse_show_line_args(args: &[String]) -> Result<(GitBranchName, GitRemoteName), String> {
    let mut base = None;
    let mut remote = None;
    let mut remaining = args;
    while let Some(arg) = remaining.first() {
        let consumed =
            parse_base_or_remote(arg, remaining, &mut base, &mut remote)?.ok_or_else(|| {
                format!("unknown `pr merge --show-line` option `{arg}` ({USAGE_HINT})")
            })?;
        remaining = &remaining[consumed..];
    }
    let remote = parse_remote(remote)?;
    base.map_or_else(|| parse_base_branch("main"), Ok).map(|base| (base, remote))
}

#[derive(Deserialize)]
struct RawLinePull {
    number: u32,
    state: String,
    draft: bool,
    head: RawLineRef,
    base: RawLineRef,
}

#[derive(Deserialize)]
struct RawLineRef {
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    repo: Option<RawLineRepo>,
}

#[derive(Deserialize)]
struct RawLineRepo {
    full_name: String,
}

#[derive(Deserialize)]
struct RawBranchHead {
    commit: RawBranchCommit,
}

#[derive(Deserialize)]
struct RawBranchCommit {
    sha: String,
}

enum LineReadError {
    Retry(String),
    Fatal(String),
}

impl From<String> for LineReadError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

fn show_merge_line(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    base: &GitBranchName,
    remote: &GitRemoteName,
) -> Result<String, String> {
    reject_shallow_repository(runner, cwd)?;
    let remote_urls =
        run_checked(runner, "git", &["remote", "get-url", "--all", remote.as_str()], cwd)?;
    let url = parse_single_remote_url(&remote_urls, remote, "fetch")?;
    let repo = parse_github_repo_slug_from_url(&url)?;
    let mut reason = String::new();
    for _ in 0..3 {
        match observe_merge_line(runner, cwd, base, &url, &repo) {
            Ok(observation) => {
                let steps = trial_line_steps(
                    runner,
                    cwd,
                    &observation,
                    &std::env::temp_dir(),
                    Path::new("/dev/urandom"),
                )?;
                return Ok(format_merge_line(base, &observation, &steps));
            }
            Err(LineReadError::Retry(message)) => reason = message,
            Err(LineReadError::Fatal(message)) => return Err(message),
        }
    }
    Err(format!("could not read a stable merge line for `{base}` after 3 attempts: {reason}"))
}

fn read_line_base(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    base: &GitBranchName,
    repo: &str,
) -> Result<FullGitSha, String> {
    let endpoint = format!("repos/{repo}/branches/{}", encode_branch_path_segment(base));
    let branch: RawBranchHead = serde_json::from_str(&run_checked(
        runner,
        "gh",
        &["api", "--hostname", "github.com", &endpoint],
        cwd,
    )?)
    .map_err(|err| format!("failed to parse GitHub base branch JSON: {err}"))?;
    parse_fetched_sha(&branch.commit.sha, base.as_str())
}

fn observe_merge_line(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    base: &GitBranchName,
    url: &str,
    repo: &str,
) -> Result<LineObservation, LineReadError> {
    let base_sha = read_line_base(runner, cwd, base, repo)?;
    let encoded_base = encode_branch_path_segment(base);
    let pulls_endpoint = format!("repos/{repo}/pulls?state=open&base={encoded_base}&per_page=100");
    let pulls_json = run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--hostname", "github.com", &pulls_endpoint],
        cwd,
    )?;
    let pages: Vec<Vec<RawLinePull>> =
        parse_paginated_json_pages(&pulls_json, "GitHub pull requests")?;
    let mut seen = BTreeSet::new();
    let mut pulls = Vec::new();
    for pull in pages.into_iter().flatten() {
        let base_repo = pull.base.repo.as_ref().map_or("<missing>", |repo| repo.full_name.as_str());
        if !base_repo.eq_ignore_ascii_case(repo) {
            return Err(format!(
                "PR #{} base repository `{base_repo}` does not match remote repository `{repo}`",
                pull.number
            )
            .into());
        }
        if pull.head.repo.as_ref().is_some_and(|head| head.full_name.eq_ignore_ascii_case(repo))
            && seen.insert(pull.number)
        {
            pulls.push(pull);
        }
    }

    let required = read_required_checks(runner, cwd, repo, base)?;
    if required.is_empty() {
        return Err(format!("no required status checks in branch rules for `{base}`").into());
    }
    let heads = pulls
        .iter()
        .map(|pull| parse_fetched_sha(&pull.head.sha, "pull request head"))
        .collect::<Result<Vec<_>, _>>()?;
    if !heads.is_empty() {
        fetch_line_commits(runner, cwd, url, &base_sha, &heads).map_err(|err| {
            LineReadError::Retry(format!("could not fetch the observed base and PR heads: {err}"))
        })?;
    }

    let mut observed = Vec::with_capacity(pulls.len());
    for (pull, head) in pulls.into_iter().zip(heads) {
        if is_git_ancestor(runner, cwd, &head, &base_sha)? {
            continue;
        }
        let (feature_head, queued_head) =
            read_line_head(runner, cwd, head, &pull.head.branch, base, &base_sha)?;
        let ready = line_pull_is_ready(&pull, base);
        if !ready && queued_head.is_none() {
            continue;
        }
        let number = PullRequestNumber::from_u32(pull.number)
            .ok_or_else(|| format!("invalid GitHub pull request number `{}`", pull.number))?;
        let feature_build =
            read_line_build(runner, cwd, repo, &feature_head, &required, LineCommit::FeatureHead)?;
        let queued = if let Some(QueuedHead { place, first_parent, merge }) = queued_head {
            let build = read_line_build(runner, cwd, repo, &merge, &required, LineCommit::Merge)?;
            Some(QueuedMerge { place, first_parent, merge, build })
        } else {
            None
        };
        observed.push(LinePull { number, feature_head, feature_build, ready, queued });
    }
    let refreshed = read_line_base(runner, cwd, base, repo)?;
    if refreshed != base_sha {
        return Err(LineReadError::Retry(format!(
            "`{base}` moved from `{base_sha}` to `{refreshed}` while reading the line"
        )));
    }
    Ok(LineObservation { base: base_sha, pulls: observed })
}

fn line_pull_is_ready(pull: &RawLinePull, base: &GitBranchName) -> bool {
    pull.state == "open" && !pull.draft && pull.base.branch == base.as_str()
}

fn fetch_line_commits(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    url: &str,
    base: &FullGitSha,
    heads: &[FullGitSha],
) -> Result<(), String> {
    let shas: BTreeSet<_> = std::iter::once(base).chain(heads).map(FullGitSha::as_str).collect();
    let mut args = vec![
        "fetch",
        "--no-tags",
        "--no-prune",
        "--no-prune-tags",
        "--no-auto-maintenance",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        "--no-write-commit-graph",
        "--refmap=",
        VERIFIED_REMOTE_SLOT,
    ];
    args.extend(shas);
    drop(run_checked_with_verified_remote(runner, cwd, url, &args)?);
    Ok(())
}

/// The merge commit of a PR in line, before its build is read.
#[derive(Debug)]
struct QueuedHead {
    place: QueuePlace,
    first_parent: FullGitSha,
    merge: FullGitSha,
}

/// The trailer names the place of a PR in line. The subject must be
/// `Merge <branch> onto <base>`, and each `Task` trailer must be valid.
const LINE_HEAD_FORMAT: &str = "--format=%P%x00%s%x00%(trailers:key=Queue-Place,valueonly,unfold)%x00%(trailers:key=Task,valueonly,unfold,separator=%x0a)";

fn read_line_head(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    head: FullGitSha,
    branch: &str,
    base: &GitBranchName,
    base_sha: &FullGitSha,
) -> Result<(FullGitSha, Option<QueuedHead>), String> {
    let raw = run_checked(
        runner,
        "git",
        &[
            "--no-replace-objects",
            "show",
            "-s",
            "--no-show-signature",
            LINE_HEAD_FORMAT,
            head.as_str(),
        ],
        cwd,
    )?;
    let (feature, queued) = parse_line_head(&raw, &head, branch, base.as_str())?;
    if feature != head && is_git_ancestor(runner, cwd, &feature, base_sha)? {
        Ok((head, None))
    } else {
        Ok((feature, queued))
    }
}

fn parse_line_head(
    raw: &str,
    head: &FullGitSha,
    branch: &str,
    base: &str,
) -> Result<(FullGitSha, Option<QueuedHead>), String> {
    let fields: Vec<_> = raw.split('\0').collect();
    let [parents, subject, place, task] = fields.as_slice() else {
        return Err(format!("invalid `git show` output for PR head `{head}`"));
    };
    let parents: Vec<_> = parents
        .split_ascii_whitespace()
        .map(|parent| parse_fetched_sha(parent, "PR head parent"))
        .collect::<Result<_, _>>()?;
    let [first_parent, feature] = parents.as_slice() else {
        return Ok((head.clone(), None));
    };
    // Strip the format's final newline, preserving empty trailer values.
    let tasks = task.strip_suffix('\n').unwrap_or(task);
    if *subject != format!("Merge {branch} onto {base}")
        || !tasks.split('\n').all(|task| TaskId::try_new(task.to_owned()).is_ok())
    {
        return Ok((head.clone(), None));
    }
    if place.is_empty() {
        return Ok((feature.clone(), None));
    }
    let raw_place = place.strip_suffix('\n').unwrap_or(place);
    if !raw_place.bytes().all(|ch| ch.is_ascii_digit()) {
        return Ok((head.clone(), None));
    }
    let Some(place) = raw_place.parse::<u32>().ok().and_then(QueuePlace::from_u32) else {
        return Ok((head.clone(), None));
    };
    Ok((
        feature.clone(),
        Some(QueuedHead { place, first_parent: first_parent.clone(), merge: head.clone() }),
    ))
}

#[derive(Clone, Copy)]
enum LineCommit {
    Merge,
    FeatureHead,
}

fn read_line_build(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    repo: &str,
    sha: &FullGitSha,
    required: &BTreeSet<String>,
    kind: LineCommit,
) -> Result<BuildState, LineReadError> {
    let (runs, statuses) = read_commit_checks(runner, cwd, repo, sha)?;
    let label = format!("merge-line commit `{sha}`");
    let run_pages = parse_commit_check_runs(&label, &runs)?;
    check_run_row_count(&label, &run_pages).map_err(LineReadError::Retry)?;
    let runs: Vec<_> = run_pages.into_iter().flat_map(|page| page.check_runs).collect();
    let pages = parse_commit_statuses(&label, &statuses)?;
    check_status_row_count(&label, &pages).map_err(LineReadError::Retry)?;
    let aggregate = combined_status_states(&pages).map(commit_status_state).max();
    let statuses: Vec<_> = pages.into_iter().flat_map(|page| page.statuses).collect();
    let build = summarize_line_build(required, &runs, &statuses, kind);
    Ok(aggregate.map_or(build, |state| state.max(build)))
}

fn rejected_line_check_state(
    outcome: CheckRunOutcomeClass,
    status: &str,
    conclusion: &str,
) -> BuildState {
    match outcome {
        CheckRunOutcomeClass::CompletedSuccess => BuildState::Missing,
        CheckRunOutcomeClass::CompletedCancelled | CheckRunOutcomeClass::CompletedSkipped => {
            BuildState::Cancelled
        }
        CheckRunOutcomeClass::OtherNonPassing => match status.to_ascii_lowercase().as_str() {
            "queued" | "in_progress" | "requested" | "waiting" | "pending" => BuildState::Running,
            "completed" => match conclusion.to_ascii_lowercase().as_str() {
                "failure" | "timed_out" | "action_required" | "startup_failure" | "stale"
                | "neutral" => BuildState::Failed,
                _ => BuildState::Missing,
            },
            _ => BuildState::Missing,
        },
    }
}

fn commit_status_state(state: &str) -> BuildState {
    match state.trim().to_ascii_lowercase().as_str() {
        "success" => BuildState::Passed,
        "failure" | "error" => BuildState::Failed,
        "pending" => BuildState::Running,
        _ => BuildState::Missing,
    }
}

fn summarize_line_build(
    required: &BTreeSet<String>,
    runs: &[RawCommitCheckRun],
    statuses: &[RawCommitStatus],
    kind: LineCommit,
) -> BuildState {
    let classified_runs = runs.iter().map(|run| {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        let outcome = classify_check_run_outcome(status, conclusion);
        let role = classify_check_run_role(name);
        (name, status, conclusion, outcome, role)
    });
    let mut passing_runs = BTreeSet::new();
    for (name, _, _, outcome, role) in classified_runs.clone() {
        if outcome == CheckRunOutcomeClass::CompletedSuccess && role != CheckRunRole::FailFastHelper
        {
            passing_runs.insert(name);
        }
    }

    let mut build = BuildState::Passed;
    for (name, status, conclusion, outcome, role) in classified_runs {
        let rejected = match kind {
            LineCommit::Merge => {
                decide_head_check_run(
                    outcome,
                    role,
                    HeadCheckScope::PullRequestHead,
                    required.contains(name),
                    passing_runs.contains(name),
                ) == HeadCheckRunDecision::Reject
            }
            LineCommit::FeatureHead => {
                decide_ancestor_check_run(outcome, role) == AncestorCheckRunDecision::Reject
            }
        };
        if rejected {
            build = build.max(rejected_line_check_state(outcome, status, conclusion));
        }
        // `pr merge` refuses a check without a name.
        if name.is_empty() {
            build = build.max(BuildState::Missing);
        }
    }
    let mut passing = passing_runs;
    for status in statuses {
        let state = commit_status_state(&status.state);
        let context = status.context.trim();
        if state == BuildState::Passed
            && classify_check_run_role(context) != CheckRunRole::FailFastHelper
        {
            passing.insert(context);
        }
        build = build.max(state);
        if context.is_empty() {
            build = build.max(BuildState::Missing);
        }
    }
    if passing.is_empty() || required.iter().any(|name| !passing.contains(name.as_str())) {
        build = build.max(BuildState::Missing);
    }
    build
}

fn trial_line_steps(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    observation: &LineObservation,
    scratch_parent: &Path,
    entropy: &Path,
) -> Result<Vec<LineStep>, String> {
    let pulls: BTreeMap<_, _> = observation.pulls.iter().map(|pull| (pull.number, pull)).collect();
    let mut scratch: Option<String> = None;
    let mut commits: BTreeMap<_, _> = observation
        .pulls
        .iter()
        .filter_map(|pull| pull.queued.as_ref().map(|queued| (pull.number, queued.merge.clone())))
        .collect();
    let result = next_steps(observation, &mut |kept, number| {
        // A kept PR either reused its queued commit or succeeded in an earlier trial.
        let target = kept.last().map_or(&observation.base, |parent| &commits[parent]);
        let feature = &pulls[&number].feature_head;
        let object_dir = if let Some(path) = &scratch {
            path
        } else {
            let path = scratch.insert(create_line_scratch(scratch_parent, entropy)?);
            init_line_scratch(runner, cwd, Path::new(path))?;
            path
        };
        let Some(commit) = trial_merge(runner, cwd, target, feature, object_dir)? else {
            return Ok::<_, String>(false);
        };
        commits.insert(number, commit);
        Ok(true)
    });
    if let Some(scratch) = scratch {
        finish_line_trial(Path::new(&scratch), result)
    } else {
        result
    }
}

fn finish_line_trial(
    scratch: &Path,
    result: Result<Vec<LineStep>, String>,
) -> Result<Vec<LineStep>, String> {
    let removed = fs::remove_dir_all(scratch)
        .map_err(|err| format!("remove merge-tree scratch directory: {err}"));
    let steps = result?;
    removed?;
    Ok(steps)
}

fn create_line_scratch(parent: &Path, entropy: &Path) -> Result<String, String> {
    let nonce = format_nonce_hex(read_os_nonce_from(entropy)?);
    let scratch = parent.join(format!("symbiote-merge-line-{nonce}"));
    let path = scratch.to_str().ok_or("merge-tree scratch directory must be UTF-8")?;
    fs::create_dir(path).map_err(|err| format!("create merge-tree scratch directory: {err}"))?;
    Ok(path.to_owned())
}

fn init_line_scratch(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    scratch: &Path,
) -> Result<(), String> {
    // Git writes the trial objects here and reads the original objects via alternates.
    let raw_objects = run_checked(
        runner,
        "git",
        &["rev-parse", "--path-format=absolute", "--git-path", "objects"],
        cwd,
    )?;
    let objects = raw_objects.trim_end_matches('\n');
    if !Path::new(objects).is_absolute() || objects.contains('\n') {
        return Err("invalid Git object directory for merge-tree".to_owned());
    }
    fs::create_dir_all(scratch.join("info")).map_err(|err| err.to_string())?;
    fs::write(scratch.join("info/alternates"), format!("{objects}\n"))
        .map_err(|err| err.to_string())
}

fn parse_merge_tree_sha(stdout: &str) -> Result<FullGitSha, String> {
    parse_fetched_sha(stdout.split('\0').next().unwrap_or(""), "merge-tree result")
}

fn trial_merge(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    target: &FullGitSha,
    feature: &FullGitSha,
    object_dir: &str,
) -> Result<Option<FullGitSha>, String> {
    let env = [("GIT_OBJECT_DIRECTORY", object_dir)];
    let ancestry = ["--no-replace-objects", "merge-base", target.as_str(), feature.as_str()];
    let output = runner.run_with_env("git", &ancestry, cwd, &env)?;
    if output.status_code == Some(1) {
        return Ok(None);
    }
    drop(check_command_output("git", &ancestry, output)?);
    let args = [
        "--no-replace-objects",
        "merge-tree",
        "--write-tree",
        "--name-only",
        "-z",
        target.as_str(),
        feature.as_str(),
    ];
    let output = runner.run_with_env("git", &args, cwd, &env)?;
    if output.status_code == Some(1) {
        // Git can report a conflict of renamed directories without naming a file.
        drop(parse_merge_tree_sha(&output.stdout)?);
        return Ok(None);
    }
    let stdout = check_command_output("git", &args, output)?;
    let tree = parse_merge_tree_sha(&stdout)?;
    let args = [
        "commit-tree",
        tree.as_str(),
        "-p",
        target.as_str(),
        "-p",
        feature.as_str(),
        "-m",
        "Test merge for pr merge --show-line",
    ];
    let env = [
        ("GIT_OBJECT_DIRECTORY", object_dir),
        ("GIT_AUTHOR_NAME", "Symbiote"),
        ("GIT_AUTHOR_EMAIL", "symbiote@localhost"),
        ("GIT_COMMITTER_NAME", "Symbiote"),
        ("GIT_COMMITTER_EMAIL", "symbiote@localhost"),
    ];
    let output = runner.run_with_env("git", &args, cwd, &env)?;
    let stdout = check_command_output("git", &args, output)?;
    Ok(Some(parse_fetched_sha(&stdout, "merge-line trial commit")?))
}

fn format_merge_line(
    base: &GitBranchName,
    observation: &LineObservation,
    steps: &[LineStep],
) -> String {
    let mut report = format!("Base {base} at {}\n\nIn line\n", observation.base);
    let mut queued: Vec<_> = observation
        .pulls
        .iter()
        .filter_map(|pull| pull.queued.as_ref().map(|queued| (pull, queued)))
        .collect();
    queued.sort_by_key(|(pull, queued)| (queued.place, pull.number));
    for (pull, queued) in &queued {
        let _ = writeln!(
            report,
            "  {}. PR #{} — feature {} ({}), merge {} ({})",
            queued.place,
            pull.number,
            pull.feature_head,
            build_text(pull.feature_build),
            queued.merge,
            build_text(queued.build),
        );
    }
    if queued.is_empty() {
        report.push_str("  No PRs in line.\n");
    }
    report.push_str("\nCould join\n");
    let mut ready: Vec<_> = observation.pulls.iter().filter(|pull| pull.can_join()).collect();
    ready.sort_unstable();
    for pull in &ready {
        let _ = writeln!(report, "  PR #{} — feature {} passed", pull.number, pull.feature_head);
    }
    if ready.is_empty() {
        report.push_str("  No ready PRs with a passed feature build.\n");
    }
    report.push_str("\nCannot join yet\n");
    let mut early: Vec<_> =
        observation.pulls.iter().filter(|pull| pull.queued.is_none() && !pull.can_join()).collect();
    early.sort_unstable();
    for pull in &early {
        let build = build_text(pull.feature_build);
        let _ = writeln!(report, "  PR #{} — feature {} ({build})", pull.number, pull.feature_head);
    }
    if early.is_empty() {
        report.push_str("  No other ready PRs.\n");
    }
    report.push_str("\nNext steps\n");
    for step in steps {
        let _ = writeln!(report, "  {}", format_line_step(base, step));
    }
    if steps.is_empty() {
        report.push_str("  No steps.\n");
    }
    report
}

const fn build_text(build: BuildState) -> &'static str {
    match build {
        BuildState::Passed => "passed",
        BuildState::Missing => "no complete result",
        BuildState::Cancelled => "cancelled or skipped",
        BuildState::Running => "running",
        BuildState::Failed => "failed",
    }
}

fn format_line_step(base: &GitBranchName, step: &LineStep) -> String {
    let parent = |on| match on {
        LineParent::Base => base.to_string(),
        LineParent::After(pull) => format!("PR #{pull}"),
    };
    match step {
        LineStep::FastForward(green) => {
            format!("Fast-forward {base} to {} from PR #{}.", green.merge(), green.number())
        }
        LineStep::Restack { pull, on } => format!("Restack PR #{pull} on {}.", parent(*on)),
        LineStep::Join { pull, on } => format!("Join PR #{pull} on {}.", parent(*on)),
        LineStep::TakeOut { pull, reason: TakeOutReason::Failed } => {
            format!("Take PR #{pull} out of line because its build failed.")
        }
        LineStep::TakeOut { pull, reason: TakeOutReason::Cancelled } => {
            format!("Take PR #{pull} out of line because its build was cancelled or skipped.")
        }
        LineStep::TakeOut { pull, reason: TakeOutReason::Conflict } => {
            format!("Take PR #{pull} out of line because it does not merge cleanly.")
        }
        LineStep::TakeOut { pull, reason: TakeOutReason::NotReady } => {
            format!("Take PR #{pull} out of line because it is not ready.")
        }
        LineStep::TakeOut { pull, reason: TakeOutReason::FeatureBuild } => {
            format!(
                "Take PR #{pull} out of line because its feature build failed, was cancelled or was skipped."
            )
        }
        LineStep::Blocked { pull } => {
            format!("PR #{pull} cannot join the line because it does not merge cleanly.")
        }
        LineStep::Wait { pull } => format!("Wait on PR #{pull}."),
    }
}

/// Parse CLI arguments for `cargo xtask pr merge --prepare <TARGET_SHA> <FEATURE_SHA> <HEAD_BRANCH> --task <TASK_ID> [--target-label <LABEL>]`.
pub(crate) fn parse_prepare_args(extra_args: &[String]) -> Result<PrepareCandidateRequest, String> {
    let mut positional: Vec<&str> = Vec::new();
    let mut target_label: Option<String> = None;
    let mut task_id: Option<TaskId> = None;
    let mut idx = 0usize;
    while idx < extra_args.len() {
        let arg = extra_args[idx].as_str();
        if arg == "--target-label" {
            let value = extra_args
                .get(idx + 1)
                .ok_or_else(|| format!("`--target-label` requires a value ({USAGE_HINT})"))?;
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(format!("`--target-label` cannot be empty ({USAGE_HINT})"));
            }
            target_label = Some(trimmed.to_owned());
            idx += 2;
        } else if arg == "--task" {
            let value = extra_args
                .get(idx + 1)
                .ok_or_else(|| format!("`--task` requires a task ID ({USAGE_HINT})"))?;
            task_id = Some(
                TaskId::try_new(value.clone())
                    .map_err(|err| format!("invalid `--task` ID `{value}`: {err}"))?,
            );
            idx += 2;
        } else if arg.starts_with('-') {
            return Err(format!("unknown `pr merge --prepare` option `{arg}` ({USAGE_HINT})"));
        } else {
            positional.push(arg);
            idx += 1;
        }
    }
    let [raw_target, raw_feature, raw_branch] = positional.as_slice() else {
        return Err(format!(
            "`--prepare` requires `<TARGET_SHA> <FEATURE_SHA> <HEAD_BRANCH>` ({USAGE_HINT})"
        ));
    };
    let task_id =
        task_id.ok_or_else(|| format!("`--prepare` requires `--task <TASK_ID>` ({USAGE_HINT})"))?;
    let target_sha = parse_fetched_sha(raw_target, "target SHA")?;
    let feature_head_sha = parse_fetched_sha(raw_feature, "feature head SHA")?;
    let head_branch = GitBranchName::try_new((*raw_branch).to_owned())
        .map_err(|err| format!("invalid `<HEAD_BRANCH>` `{raw_branch}`: {err}"))?;
    Ok(PrepareCandidateRequest {
        target_sha,
        target_label: target_label.unwrap_or_else(|| "main".to_owned()),
        feature_head_sha,
        head_branch,
        task_id,
    })
}

/// Parse CLI arguments for `cargo xtask pr merge`.
pub(crate) fn parse_args(extra_args: &[String]) -> Result<MergePrArgs, String> {
    let mut pr_number: Option<PullRequestNumber> = None;
    let mut expected_base: Option<GitBranchName> = None;
    let mut raw_remote: Option<&str> = None;
    let mut dry_run = false;

    let mut remaining = extra_args;
    while let Some(arg) = remaining.first() {
        let consumed = if arg == "--dry-run" {
            dry_run = true;
            1
        } else if let Some(consumed) =
            parse_base_or_remote(arg, remaining, &mut expected_base, &mut raw_remote)?
        {
            consumed
        } else if arg.starts_with('-') {
            return Err(format!("unknown `pr merge` option `{arg}` ({USAGE_HINT})"));
        } else {
            if pr_number.is_some() {
                return Err(format!(
                    "unexpected extra argument `{arg}`; specify only one `<PR>` number ({USAGE_HINT})"
                ));
            }
            let parsed = arg.trim().parse::<PullRequestNumber>().map_err(|err| {
                format!("invalid pull request number `{arg}`: {err} ({USAGE_HINT})")
            })?;
            pr_number = Some(parsed);
            1
        };
        remaining = &remaining[consumed..];
    }

    let pr_number =
        pr_number.ok_or_else(|| format!("missing required `<PR>` number ({USAGE_HINT})"))?;
    let remote = parse_remote(raw_remote)?;

    Ok(MergePrArgs { pr_number, expected_base, remote, dry_run })
}

fn parse_base_or_remote<'a>(
    arg: &'a str,
    args: &'a [String],
    base: &mut Option<GitBranchName>,
    remote: &mut Option<&'a str>,
) -> Result<Option<usize>, String> {
    if arg == "--base" {
        let value =
            args.get(1).ok_or_else(|| format!("`--base` requires a branch name ({USAGE_HINT})"))?;
        set_expected_base(base, value)?;
        Ok(Some(2))
    } else if let Some(value) = arg.strip_prefix("--base=") {
        set_expected_base(base, value)?;
        Ok(Some(1))
    } else if arg == "--remote" {
        let value = args
            .get(1)
            .ok_or_else(|| format!("`--remote` requires a remote name ({USAGE_HINT})"))?;
        set_raw_remote(remote, value)?;
        Ok(Some(2))
    } else if let Some(value) = arg.strip_prefix("--remote=") {
        set_raw_remote(remote, value)?;
        Ok(Some(1))
    } else {
        Ok(None)
    }
}

fn parse_remote(raw_remote: Option<&str>) -> Result<GitRemoteName, String> {
    let remote_name = raw_remote.unwrap_or(DEFAULT_REMOTE);
    GitRemoteName::try_new(remote_name.to_owned())
        .map_err(|err| format!("invalid `--remote` name `{remote_name}`: {err}"))
}

fn set_expected_base(slot: &mut Option<GitBranchName>, raw: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--base` option ({USAGE_HINT})"));
    }
    *slot = Some(parse_base_branch(raw)?);
    Ok(())
}

fn parse_base_branch(raw: &str) -> Result<GitBranchName, String> {
    GitBranchName::try_new(raw.to_owned())
        .map_err(|err| format!("invalid `--base` branch `{raw}`: {err}"))
}

fn set_raw_remote<'a>(slot: &mut Option<&'a str>, raw: &'a str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--remote` option ({USAGE_HINT})"));
    }
    *slot = Some(raw);
    Ok(())
}

/// Parse validated pull request metadata from `gh pr view --json ...` output.
pub(crate) fn parse_pr_snapshot(raw_json: &str) -> Result<PullRequestSnapshot, String> {
    let raw: RawPullRequest = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse `gh pr view` JSON: {err}"))?;

    let number = PullRequestNumber::from_u32(raw.number).ok_or_else(|| {
        format!("invalid pull request number `{}` in `gh pr view` JSON", raw.number)
    })?;
    let url = raw.url.trim().to_owned();
    if url.is_empty() {
        return Err("`gh pr view` returned an empty pull request `url`".to_owned());
    }
    let state = PrState::parse(raw.state.trim())
        .map_err(|err| format!("unsupported PR `state` `{}`: {err}", raw.state))?;
    let base_ref_name = GitBranchName::try_new(raw.base_ref_name.clone())
        .map_err(|err| format!("invalid PR `baseRefName` `{}`: {err}", raw.base_ref_name))?;
    let head_ref_name = GitBranchName::try_new(raw.head_ref_name.clone())
        .map_err(|err| format!("invalid PR `headRefName` `{}`: {err}", raw.head_ref_name))?;
    let head_ref_oid = FullGitSha::try_new(raw.head_ref_oid.trim().to_ascii_lowercase())
        .map_err(|err| format!("invalid PR `headRefOid` `{}`: {err}", raw.head_ref_oid))?;
    let mergeable = PrMergeableState::parse(raw.mergeable.trim())
        .map_err(|err| format!("unsupported PR `mergeable` state `{}`: {err}", raw.mergeable))?;
    let merge_state_status =
        PrMergeStateStatus::parse(raw.merge_state_status.trim()).map_err(|err| {
            format!("unsupported PR `mergeStateStatus` `{}`: {err}", raw.merge_state_status)
        })?;
    let review_decision = if raw.review_decision.trim().is_empty() {
        None
    } else {
        Some(PrReviewDecision::parse(raw.review_decision.trim()).map_err(|err| {
            format!("unsupported PR `reviewDecision` `{}`: {err}", raw.review_decision)
        })?)
    };

    let mut status_checks = Vec::with_capacity(raw.status_check_rollup.len());
    for entry in raw.status_check_rollup {
        match entry.typename.trim() {
            "CheckRun" => {
                let name = entry.name.trim().to_owned();
                if name.is_empty() {
                    return Err(
                        "`statusCheckRollup` contains a `CheckRun` with an empty `name`".to_owned()
                    );
                }
                status_checks.push(StatusCheck::CheckRun {
                    name,
                    status: entry.status.trim().to_ascii_uppercase(),
                    conclusion: entry.conclusion.trim().to_ascii_uppercase(),
                });
            }
            "StatusContext" => {
                let context = entry.context.trim().to_owned();
                if context.is_empty() {
                    return Err(
                        "`statusCheckRollup` contains a `StatusContext` with an empty `context`"
                            .to_owned(),
                    );
                }
                status_checks.push(StatusCheck::StatusContext {
                    context,
                    state: entry.state.trim().to_ascii_uppercase(),
                });
            }
            other => {
                return Err(format!(
                    "unsupported `statusCheckRollup` entry type `{other}` (expected `CheckRun` or `StatusContext`)"
                ));
            }
        }
    }

    Ok(PullRequestSnapshot {
        number,
        url,
        state,
        is_draft: raw.is_draft,
        is_cross_repository: raw.is_cross_repository,
        base_ref_name,
        head_ref_name,
        head_ref_oid,
        mergeable,
        merge_state_status,
        review_decision,
        status_checks,
    })
}

pub(crate) fn parse_paginated_json_pages<T: DeserializeOwned>(
    raw_json: &str,
    label: &str,
) -> Result<Vec<T>, String> {
    let mut pages = Vec::new();
    for page in serde_json::Deserializer::from_str(raw_json).into_iter::<T>() {
        let parsed = page.map_err(|err| format!("failed to parse {label}: {err}"))?;
        pages.push(parsed);
    }
    if pages.is_empty() {
        return Err(format!("failed to parse {label}: empty JSON response"));
    }
    Ok(pages)
}

/// Parse required status check context names from GitHub's paginated
/// `GET /repos/{owner}/{repo}/rules/branches/{branch}?per_page=100` response JSON.
pub(crate) fn parse_required_checks_from_branch_rules(
    raw_json: &str,
) -> Result<BTreeSet<String>, String> {
    let pages: Vec<Vec<RawBranchRule>> =
        parse_paginated_json_pages(raw_json, "GitHub branch rules JSON")?;
    let mut required = BTreeSet::new();
    for rules in pages {
        for rule in rules {
            if rule.rule_type != "required_status_checks" {
                continue;
            }
            if let Some(params) = rule.parameters {
                for check in params.required_status_checks {
                    let ctx = check.context.trim();
                    if !ctx.is_empty() {
                        required.insert(ctx.to_owned());
                    }
                }
            }
        }
    }
    Ok(required)
}

pub(crate) fn read_required_checks(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    repo: &str,
    base: &GitBranchName,
) -> Result<BTreeSet<String>, String> {
    let endpoint =
        format!("repos/{repo}/rules/branches/{}?per_page=100", encode_branch_path_segment(base));
    let json = run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--hostname", "github.com", &endpoint],
        cwd,
    )?;
    parse_required_checks_from_branch_rules(&json)
}

/// Percent-encode a validated [`GitBranchName`] for use as a single GitHub REST path segment.
#[must_use]
pub(crate) fn encode_branch_path_segment(branch: &GitBranchName) -> String {
    branch.as_str().replace('/', "%2F")
}

/// Validate that a pull request satisfies all fail-closed GitHub readiness
/// invariants before attempting a fast-forward push.
#[cfg(test)]
pub(crate) fn evaluate_pr_readiness(
    snapshot: &PullRequestSnapshot,
    expected_base: Option<&GitBranchName>,
    required_checks: &BTreeSet<String>,
) -> Result<usize, String> {
    evaluate_pr_readiness_with_passing(snapshot, expected_base, required_checks)
        .map(|(count, _)| count)
}

fn collect_passing_check_run_names(status_checks: &[StatusCheck]) -> BTreeSet<&str> {
    let mut passing = BTreeSet::new();
    for check in status_checks {
        if let StatusCheck::CheckRun { name, status, conclusion } = check
            && classify_check_run_outcome(status, conclusion)
                == CheckRunOutcomeClass::CompletedSuccess
            && classify_check_run_role(name) != CheckRunRole::FailFastHelper
        {
            passing.insert(name.as_str());
        }
    }
    passing
}

const CI_RECOVERY: &str = "If a run failed or was cancelled, wait until no other run of this pull request is active, since a rerun cancels it, and then repeat it with `gh run rerun`. A commit that is not on the base yet can also be left out by a rebase.";

fn evaluate_pr_status_checks(
    snapshot: &PullRequestSnapshot,
    required_checks: &BTreeSet<String>,
) -> Result<(usize, BTreeSet<String>, BTreeSet<String>), String> {
    let pr = snapshot.number;
    let commit = &snapshot.head_ref_oid;
    let status_checks = &snapshot.status_checks;
    let passing_check_run_names = collect_passing_check_run_names(status_checks);
    let mut passed_count = 0usize;
    let mut passing_check_runs = BTreeSet::new();
    let mut passing_status_contexts = BTreeSet::new();
    for check in status_checks {
        match check {
            StatusCheck::CheckRun { name, status, conclusion } => {
                let outcome = classify_check_run_outcome(status, conclusion);
                let role = classify_check_run_role(name);
                let is_required = required_checks.contains(name.as_str());
                let has_same_name_passing_run = passing_check_run_names.contains(name.as_str());
                match decide_head_check_run(
                    outcome,
                    role,
                    HeadCheckScope::PullRequestHead,
                    is_required,
                    has_same_name_passing_run,
                ) {
                    HeadCheckRunDecision::Pass => {
                        passed_count += 1;
                        passing_check_runs.insert(name.clone());
                    }
                    HeadCheckRunDecision::Ignore => {}
                    HeadCheckRunDecision::Reject => {
                        if status != "COMPLETED" {
                            return Err(format!(
                                "PR #{pr} commit `{commit}` check `{name}` is `{status}` (expected `COMPLETED`/`SUCCESS`)"
                            ));
                        }
                        return Err(format!(
                            "PR #{pr} commit `{commit}` check `{name}` concluded with `{conclusion}` (expected `SUCCESS`). {CI_RECOVERY}"
                        ));
                    }
                }
            }
            StatusCheck::StatusContext { context, state } => {
                if state != "SUCCESS" {
                    return Err(format!(
                        "PR #{pr} commit `{commit}` status context `{context}` is `{state}` (expected `SUCCESS`). {CI_RECOVERY}"
                    ));
                }
                passed_count += 1;
                passing_status_contexts.insert(context.clone());
            }
        }
    }
    Ok((passed_count, passing_check_runs, passing_status_contexts))
}

fn evaluate_pr_readiness_with_passing(
    snapshot: &PullRequestSnapshot,
    expected_base: Option<&GitBranchName>,
    required_checks: &BTreeSet<String>,
) -> Result<(usize, BTreeSet<String>), String> {
    let pr = snapshot.number;
    if let Some(expected) = expected_base
        && snapshot.base_ref_name != *expected
    {
        return Err(format!(
            "PR #{pr} targets base branch `{}`, which does not match `--base {}`",
            snapshot.base_ref_name, expected,
        ));
    }
    if snapshot.state != PrState::Open {
        return Err(format!("PR #{pr} is `{}`, not `OPEN`", snapshot.state.as_str()));
    }
    if snapshot.is_draft {
        return Err(format!("PR #{pr} is still a draft"));
    }
    if !snapshot.is_cross_repository && snapshot.head_ref_name == snapshot.base_ref_name {
        return Err(format!(
            "PR #{pr} head branch `{}` matches base branch `{}` in the same repository",
            snapshot.head_ref_name, snapshot.base_ref_name,
        ));
    }
    if snapshot.mergeable != PrMergeableState::Mergeable {
        return Err(format!(
            "PR #{pr} mergeable state is `{}`, expected `MERGEABLE`",
            snapshot.mergeable.as_str(),
        ));
    }
    if let Some(decision) = snapshot.review_decision
        && decision.blocks_merge()
    {
        return Err(format!("PR #{pr} review decision `{}` blocks merge", decision.as_str()));
    }
    if !snapshot.merge_state_status.is_ready_for_ff() {
        return Err(format!(
            "PR #{pr} mergeStateStatus is `{}`, expected `CLEAN` or `HAS_HOOKS`",
            snapshot.merge_state_status.as_str(),
        ));
    }
    if snapshot.status_checks.is_empty() {
        return Err(format!(
            "PR #{pr} has no status checks recorded on `{}`; refusing to fast-forward unverified commits",
            snapshot.head_ref_oid,
        ));
    }

    let (passed_count, passing_check_runs, passing_status_contexts) =
        evaluate_pr_status_checks(snapshot, required_checks)?;
    if passed_count == 0 {
        return Err(format!(
            "PR #{pr} has no passing status checks recorded on `{}`; refusing to fast-forward unverified commits",
            snapshot.head_ref_oid,
        ));
    }

    let missing_required: Vec<&str> = required_checks
        .iter()
        .filter(|req| {
            !passing_check_runs.contains(req.as_str())
                && !passing_status_contexts.contains(req.as_str())
        })
        .map(String::as_str)
        .collect();
    if !missing_required.is_empty() {
        return Err(format!(
            "PR #{pr} is missing required branch-rule status check(s) for `{}`: {}",
            snapshot.base_ref_name,
            missing_required.join(", "),
        ));
    }

    Ok((passed_count, passing_check_runs))
}

/// Execute `pr merge` with an injected [`CommandRunner`].
pub(crate) fn run_with_runner(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut impl CommandRunner,
) -> Result<MergePrOutcome, String> {
    let args = parse_args(extra_args)?;
    let pr_str = args.pr_number.to_string();

    let pr_json = run_checked(
        runner,
        "gh",
        &["pr", "view", &pr_str, "--json", PR_VIEW_JSON_FIELDS],
        repo_root,
    )?;
    let snapshot = parse_pr_snapshot(&pr_json)?;
    if snapshot.number != args.pr_number {
        return Err(format!(
            "`gh pr view {pr_str}` returned mismatched PR number `#{}`",
            snapshot.number
        ));
    }

    let repo_slug = parse_repo_slug(&run_checked(
        runner,
        "gh",
        &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        repo_root,
    )?)?;
    let repo_nwo = repo_slug.as_str();
    verify_pr_url_matches_repo(&snapshot, repo_nwo)?;
    let verified_url = verify_remote_matches_gh_repo(runner, repo_root, &args.remote, repo_nwo)?;
    let required_checks =
        read_required_checks(runner, repo_root, repo_nwo, &snapshot.base_ref_name)?;

    let (passed_checks, head_passing_checks) = evaluate_pr_readiness_with_passing(
        &snapshot,
        args.expected_base.as_ref(),
        &required_checks,
    )?;

    let initial_review_threads =
        verify_zero_unresolved_review_threads(runner, repo_root, &repo_slug, args.pr_number)?;

    let (old_base_sha, fetched_head_sha, feature_head) =
        fetch_and_verify_fast_forward_shas(runner, repo_root, &args, &snapshot, &verified_url)?;

    let ancestor_summary = verify_ancestor_builds_passing(
        runner,
        repo_root,
        repo_nwo,
        &old_base_sha,
        &fetched_head_sha,
        feature_head.as_ref().map(|sha| (sha, &required_checks)),
    )?;

    let (resolved_review_threads, local_branch_fast_forwarded, cleanup_report) = if args.dry_run {
        (initial_review_threads.total_count(), false, PostMergeCleanupReport::default())
    } else {
        execute_verified_live_push_and_sync(
            runner,
            repo_root,
            &args,
            &snapshot,
            &repo_slug,
            &verified_url,
            &old_base_sha,
            &fetched_head_sha,
            &required_checks,
            &head_passing_checks,
        )?
    };

    Ok(MergePrOutcome {
        pr_number: snapshot.number,
        pr_url: snapshot.url,
        remote: args.remote,
        base_branch: snapshot.base_ref_name,
        head_branch: snapshot.head_ref_name,
        old_base_sha,
        new_head_sha: fetched_head_sha,
        passed_checks,
        required_checks: required_checks.len(),
        resolved_review_threads,
        ancestor_summary,
        is_cross_repository: snapshot.is_cross_repository,
        dry_run: args.dry_run,
        local_branch_fast_forwarded,
        cleanup_report,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "executes live readiness refresh, pre-push lease push, and local base sync from verified snapshot state"
)]
fn execute_verified_live_push_and_sync(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    args: &MergePrArgs,
    snapshot: &PullRequestSnapshot,
    repo_slug: &RepoSlug,
    verified_url: &str,
    old_base_sha: &FullGitSha,
    fetched_head_sha: &FullGitSha,
    required_checks: &BTreeSet<String>,
    initial_passing_checks: &BTreeSet<String>,
) -> Result<(usize, bool, PostMergeCleanupReport), String> {
    let review_threads = refresh_pr_readiness_before_push(
        runner,
        repo_root,
        args,
        snapshot,
        repo_slug,
        fetched_head_sha,
        required_checks,
        initial_passing_checks,
    )?;
    let resolved_review_threads = review_threads.total_count();
    let verified_refs = pre_push_gate::verify_remote_refs_before_push(
        runner,
        repo_root,
        &args.remote,
        repo_slug,
        verified_url,
        &snapshot.base_ref_name,
        &snapshot.head_ref_name,
        snapshot.is_cross_repository,
        args.pr_number,
        old_base_sha,
        fetched_head_sha,
        review_threads,
    )?;
    verified_refs.push(runner)?;
    let synced = sync_local_checkout_if_on_clean_base(
        runner,
        repo_root,
        &args.remote,
        verified_url,
        &snapshot.base_ref_name,
        fetched_head_sha,
    )?;
    let cleanup = inspect_post_merge_cleanup(
        runner,
        repo_root,
        &snapshot.base_ref_name,
        &snapshot.head_ref_name,
        snapshot.is_cross_repository,
        fetched_head_sha,
    );
    Ok((resolved_review_threads, synced, cleanup))
}

#[expect(
    clippy::too_many_arguments,
    reason = "re-verifies PR repository, metadata, readiness, and passing CheckRuns immediately before push"
)]
fn refresh_pr_readiness_before_push(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    args: &MergePrArgs,
    snapshot: &PullRequestSnapshot,
    repo_slug: &RepoSlug,
    expected_head_sha: &FullGitSha,
    required_checks: &BTreeSet<String>,
    initial_passing_checks: &BTreeSet<String>,
) -> Result<ZeroUnresolvedReviewThreads, String> {
    let pr_str = args.pr_number.to_string();
    let pr_json = run_checked(
        runner,
        "gh",
        &["pr", "view", &pr_str, "--json", PR_VIEW_JSON_FIELDS],
        repo_root,
    )?;
    let refreshed = parse_pr_snapshot(&pr_json)?;
    verify_pr_url_matches_repo(&refreshed, repo_slug.as_str())?;
    let expected_identity = (
        args.pr_number,
        expected_head_sha,
        &snapshot.base_ref_name,
        &snapshot.head_ref_name,
        snapshot.is_cross_repository,
    );
    let refreshed_identity = (
        refreshed.number,
        &refreshed.head_ref_oid,
        &refreshed.base_ref_name,
        &refreshed.head_ref_name,
        refreshed.is_cross_repository,
    );
    if refreshed_identity != expected_identity {
        return Err(format!(
            "PR #{} metadata or head moved during verification before push (expected head `{expected_head_sha}`)",
            args.pr_number
        ));
    }
    let (_, refreshed_passing_checks) = evaluate_pr_readiness_with_passing(
        &refreshed,
        args.expected_base.as_ref(),
        required_checks,
    )?;
    if !initial_passing_checks.is_subset(&refreshed_passing_checks) {
        return Err(format!(
            "PR #{} passing CheckRun set shrank during verification before push",
            args.pr_number
        ));
    }
    verify_zero_unresolved_review_threads(runner, repo_root, repo_slug, args.pr_number)
}

pub(crate) mod review_thread_gate {
    use std::collections::BTreeSet;
    use std::path::Path;

    use crate::domain::{
        MAX_REVIEW_THREAD_PAGES, PullRequestNumber, RepoSlug, ReviewThreadPageSummary,
        ReviewThreadPaginationState, ReviewThreadPaginationStep, ReviewThreadRefusal,
    };

    use super::{
        CommandRunner, REVIEW_THREADS_GRAPHQL_QUERY, RawReviewThreadNode,
        RawReviewThreadsConnection, RawReviewThreadsResponse, run_checked,
    };

    /// Sealed, non-`Clone` witness proving that paginated GraphQL `reviewThreads`
    /// verification completed cleanly with zero unresolved review threads for a
    /// specific repository and pull request number.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct ZeroUnresolvedReviewThreads {
        repo: RepoSlug,
        pr_number: PullRequestNumber,
        total_count: usize,
    }

    impl ZeroUnresolvedReviewThreads {
        #[must_use]
        pub(crate) const fn repo(&self) -> &RepoSlug {
            &self.repo
        }

        #[must_use]
        pub(crate) const fn pr_number(&self) -> PullRequestNumber {
            self.pr_number
        }

        #[must_use]
        pub(crate) const fn total_count(&self) -> usize {
            self.total_count
        }
    }

    fn parse_review_threads_page(
        raw_json: &str,
        pr_number: PullRequestNumber,
    ) -> Result<RawReviewThreadsConnection, String> {
        let parsed: RawReviewThreadsResponse = serde_json::from_str(raw_json)
            .map_err(|err| format!("failed to parse GitHub GraphQL reviewThreads JSON: {err}"))?;
        if !parsed.errors.is_empty() {
            return Err(format!(
                "GitHub GraphQL reviewThreads query for PR #{pr_number} returned error(s): {}",
                parsed.errors.len(),
            ));
        }
        parsed
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request)
            .and_then(|p| p.review_threads)
            .ok_or_else(|| {
                format!(
                    "GitHub GraphQL reviewThreads response for PR #{pr_number} omitted `repository.pullRequest.reviewThreads`"
                )
            })
    }

    fn collect_review_thread_nodes(
        pr_number: PullRequestNumber,
        nodes: Vec<Option<RawReviewThreadNode>>,
        seen_ids: &mut BTreeSet<String>,
        unresolved_details: &mut Vec<String>,
    ) -> Result<(usize, usize), String> {
        let mut new_nodes = 0usize;
        let mut unresolved_in_page = 0usize;
        for maybe_node in nodes {
            let Some(node) = maybe_node else {
                return Err(format!(
                    "GitHub GraphQL reviewThreads response for PR #{pr_number} contained a null thread entry"
                ));
            };
            let id = node.id.trim();
            if id.is_empty() {
                return Err(format!(
                    "GitHub GraphQL reviewThreads response for PR #{pr_number} contained an empty thread id"
                ));
            }
            if !seen_ids.insert(id.to_owned()) {
                return Err(format!(
                    "GitHub GraphQL reviewThreads pagination for PR #{pr_number} returned duplicate thread `{id}`"
                ));
            }
            new_nodes += 1;
            if !node.is_resolved {
                unresolved_in_page += 1;
                let loc = match (node.path.as_deref(), node.line) {
                    (Some(path), Some(line)) => format!("{path}:{line}"),
                    (Some(path), None) if node.is_outdated => format!("{path} (outdated)"),
                    (Some(path), None) => path.to_owned(),
                    (None, _) => "<unknown>".to_owned(),
                };
                unresolved_details.push(format!("{loc} ({id})"));
            }
        }
        Ok((new_nodes, unresolved_in_page))
    }

    /// Format a Verus-verified [`ReviewThreadRefusal`] into a clear diagnostic error.
    #[must_use]
    pub(crate) fn format_review_thread_refusal(
        pr_number: PullRequestNumber,
        refusal: ReviewThreadRefusal,
        unresolved_details: &[String],
    ) -> String {
        match refusal {
            ReviewThreadRefusal::AlreadyTerminated | ReviewThreadRefusal::InvalidPageCounts => {
                format!(
                    "GitHub GraphQL reviewThreads state machine failed closed for PR #{pr_number}"
                )
            }
            ReviewThreadRefusal::TotalCountChanged { previous, current } => format!(
                "GitHub GraphQL reviewThreads totalCount changed during pagination for PR #{pr_number} ({previous} -> {current})"
            ),
            ReviewThreadRefusal::NodeCountExceedsTotal {
                observed_before,
                page_new_nodes,
                total_count,
            } => format!(
                "GitHub GraphQL reviewThreads pagination for PR #{pr_number} returned more threads ({observed_before} + {page_new_nodes}) than totalCount ({total_count})"
            ),
            ReviewThreadRefusal::InvalidOrRepeatedCursor => format!(
                "GitHub GraphQL reviewThreads pagination for PR #{pr_number} reported `hasNextPage: true` with a missing or repeated `endCursor`"
            ),
            ReviewThreadRefusal::PageLimitExceeded => format!(
                "GitHub GraphQL reviewThreads pagination for PR #{pr_number} exceeded {MAX_REVIEW_THREAD_PAGES} pages without completing"
            ),
            ReviewThreadRefusal::ContradictoryContinuation { observed, total_count } => format!(
                "GitHub GraphQL reviewThreads pagination for PR #{pr_number} reported contradictory `hasNextPage: true` at {observed}/{total_count} thread(s)"
            ),
            ReviewThreadRefusal::IncompleteCount { observed, total_count } => format!(
                "GitHub GraphQL reviewThreads pagination for PR #{pr_number} was incomplete (observed {observed} of {total_count} thread(s)). Refusing to merge"
            ),
            ReviewThreadRefusal::UnresolvedThreads { unresolved_count } => {
                let preview: Vec<&str> =
                    unresolved_details.iter().take(5).map(String::as_str).collect();
                format!(
                    "PR #{pr_number} has {unresolved_count} unresolved GitHub review thread(s): {}. Resolve every review thread before merging",
                    preview.join(", "),
                )
            }
        }
    }

    /// Paginate GitHub GraphQL `reviewThreads` for `pr_number` and fail closed
    /// unless the Verus-verified [`ReviewThreadPaginationState`] completes
    /// cleanly with zero unresolved review threads.
    pub(crate) fn verify_zero_unresolved_review_threads(
        runner: &mut dyn CommandRunner,
        repo_root: &Path,
        repo_slug: &RepoSlug,
        pr_number: PullRequestNumber,
    ) -> Result<ZeroUnresolvedReviewThreads, String> {
        let query_arg = format!("query={REVIEW_THREADS_GRAPHQL_QUERY}");
        let owner_arg = format!("owner={}", repo_slug.owner());
        let repo_arg = format!("repo={}", repo_slug.repo());
        let pr_arg = format!("pr={pr_number}");

        let mut state = ReviewThreadPaginationState::new();
        let mut seen_ids = BTreeSet::new();
        let mut seen_cursors = BTreeSet::new();
        let mut unresolved_details = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let cursor_arg = cursor.as_deref().map(|val| format!("cursor={val}"));
            let mut args = vec![
                "api",
                "graphql",
                "--hostname",
                "github.com",
                "-f",
                &query_arg,
                "-f",
                &owner_arg,
                "-f",
                &repo_arg,
                "-F",
                &pr_arg,
            ];
            if let Some(ref c_arg) = cursor_arg {
                args.push("-f");
                args.push(c_arg);
            }
            let raw_json = run_checked(runner, "gh", &args, repo_root)?;
            let connection = parse_review_threads_page(&raw_json, pr_number)?;
            let (page_new_nodes, page_unresolved_nodes) = collect_review_thread_nodes(
                pr_number,
                connection.nodes,
                &mut seen_ids,
                &mut unresolved_details,
            )?;

            let next_cursor = connection
                .page_info
                .end_cursor
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty());
            let next_cursor_valid = connection.page_info.has_next_page
                && next_cursor.as_ref().is_some_and(|c| seen_cursors.insert(c.clone()));

            let summary = ReviewThreadPageSummary {
                total_count: connection.total_count,
                page_new_nodes,
                page_unresolved_nodes,
                has_next_page: connection.page_info.has_next_page,
                next_cursor_valid,
            };
            let (next_state, step) = state.step(summary);
            state = next_state;
            match step {
                ReviewThreadPaginationStep::Continue => {
                    cursor = next_cursor;
                }
                ReviewThreadPaginationStep::CompleteZeroUnresolved { total_count } => {
                    return Ok(ZeroUnresolvedReviewThreads {
                        repo: repo_slug.clone(),
                        pr_number,
                        total_count,
                    });
                }
                ReviewThreadPaginationStep::Refuse(refusal) => {
                    return Err(format_review_thread_refusal(
                        pr_number,
                        refusal,
                        &unresolved_details,
                    ));
                }
            }
        }
    }
}

pub(crate) use review_thread_gate::{
    ZeroUnresolvedReviewThreads, verify_zero_unresolved_review_threads,
};

fn fetch_verified_ref_sha_from(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_url: &str,
    refspec: &str,
    label: &str,
    entropy_path: &Path,
) -> Result<FullGitSha, String> {
    let nonce = format_nonce_hex(read_os_nonce_from(entropy_path)?);
    let temp_ref = format!("refs/symbiote-tmp/fetch-{nonce}");
    let private_refspec = format!("+{refspec}:{temp_ref}");
    let fetch_res = run_checked_with_verified_remote(
        runner,
        repo_root,
        verified_url,
        &["fetch", "--no-tags", VERIFIED_REMOTE_SLOT, &private_refspec],
    );
    let peel_spec = format!("{temp_ref}^{{commit}}");
    let raw_sha = match fetch_res {
        Ok(_) => {
            run_checked(runner, "git", &["rev-parse", "--verify", "--quiet", &peel_spec], repo_root)
        }
        Err(err) => Err(err),
    };
    let cleanup_res = run_checked(runner, "git", &["update-ref", "-d", &temp_ref], repo_root);
    match (raw_sha.and_then(|sha| parse_fetched_sha(&sha, label)), cleanup_res) {
        (Ok(sha), Ok(_)) => Ok(sha),
        (Ok(_), Err(cleanup_err)) => {
            Err(format!("failed to delete temporary fetch ref `{temp_ref}`: {cleanup_err}"))
        }
        (Err(fetch_err), Ok(_)) => Err(fetch_err),
        (Err(fetch_err), Err(cleanup_err)) => Err(format!(
            "{fetch_err} (also failed to delete temporary fetch ref `{temp_ref}`: {cleanup_err})"
        )),
    }
}

/// Fetch one refspec via the verified remote URL into an invocation-private
/// temporary ref, peel it to a commit SHA, and remove the temporary ref.
pub(crate) fn fetch_verified_ref_sha(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_url: &str,
    refspec: &str,
    label: &str,
) -> Result<FullGitSha, String> {
    fetch_verified_ref_sha_from(
        runner,
        repo_root,
        verified_url,
        refspec,
        label,
        Path::new("/dev/urandom"),
    )
}

fn fetch_and_verify_fast_forward_shas(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    args: &MergePrArgs,
    snapshot: &PullRequestSnapshot,
    verified_url: &str,
) -> Result<(FullGitSha, FullGitSha, Option<FullGitSha>), String> {
    let base_refspec = format!("refs/heads/{}", snapshot.base_ref_name);
    let old_base_sha = fetch_verified_ref_sha(
        runner,
        repo_root,
        verified_url,
        &base_refspec,
        &format!("{}/{}", args.remote, snapshot.base_ref_name),
    )?;

    let pr_refspec = format!("refs/pull/{}/head", args.pr_number);
    let fetched_head_sha =
        fetch_verified_ref_sha(runner, repo_root, verified_url, &pr_refspec, &pr_refspec)?;

    if fetched_head_sha != snapshot.head_ref_oid {
        return Err(format!(
            "PR #{} head moved during verification: GitHub reported `{}`, but `{pr_refspec}` resolved to `{fetched_head_sha}`",
            args.pr_number, snapshot.head_ref_oid,
        ));
    }
    if old_base_sha == fetched_head_sha {
        return Err(format!(
            "`{}/{}` is already at `{fetched_head_sha}`; nothing to fast-forward",
            args.remote, snapshot.base_ref_name,
        ));
    }

    verify_fast_forward_ancestry(
        runner,
        repo_root,
        args.pr_number,
        &args.remote,
        &snapshot.base_ref_name,
        &old_base_sha,
        &fetched_head_sha,
    )?;

    let base_label = format!("{}/{}", args.remote, snapshot.base_ref_name);
    let feature_head = verify_minimal_dag_merge_topology(
        runner,
        repo_root,
        &base_label,
        &old_base_sha,
        &fetched_head_sha,
    )?;

    Ok((old_base_sha, fetched_head_sha, feature_head))
}

/// Build the exact `git push` argument vector binding the push to the verified
/// target remote binding, verified base commit lease, and (for same-repository
/// PRs) `--atomic` with the verified PR branch lease using `<SHA>^{commit}`
/// source refspecs, `--porcelain`, and `--no-follow-tags`.
pub(crate) fn build_bound_push_args(
    remote_target: &str,
    base_branch: &GitBranchName,
    old_base_sha: &FullGitSha,
    head_branch: &GitBranchName,
    new_head_sha: &FullGitSha,
    is_cross_repository: bool,
) -> Vec<String> {
    let base_ref = format!("refs/heads/{base_branch}");
    let base_lease = format!("--force-with-lease={base_ref}:{old_base_sha}");
    let base_refspec = format!("{new_head_sha}^{{commit}}:{base_ref}");
    if is_cross_repository {
        vec![
            "push".to_owned(),
            "--porcelain".to_owned(),
            "--no-follow-tags".to_owned(),
            base_lease,
            remote_target.to_owned(),
            base_refspec,
        ]
    } else {
        let pr_branch_ref = format!("refs/heads/{head_branch}");
        let pr_branch_lease = format!("--force-with-lease={pr_branch_ref}:{new_head_sha}");
        let pr_branch_refspec = format!("{new_head_sha}^{{commit}}:{pr_branch_ref}");
        vec![
            "push".to_owned(),
            "--porcelain".to_owned(),
            "--atomic".to_owned(),
            "--no-follow-tags".to_owned(),
            base_lease,
            pr_branch_lease,
            remote_target.to_owned(),
            base_refspec,
            pr_branch_refspec,
        ]
    }
}

/// Format a byte count into a human-readable binary unit string (`B`, `KiB`, `MiB`, `GiB`).
#[must_use]
pub(crate) fn format_bytes_human(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        let tenths = u128::from(bytes).saturating_mul(10) / u128::from(GIB);
        format!("{}.{} GiB", tenths / 10, tenths % 10)
    } else if bytes >= MIB {
        let tenths = u128::from(bytes).saturating_mul(10) / u128::from(MIB);
        format!("{}.{} MiB", tenths / 10, tenths % 10)
    } else if bytes >= KIB {
        let tenths = u128::from(bytes).saturating_mul(10) / u128::from(KIB);
        format!("{}.{} KiB", tenths / 10, tenths % 10)
    } else {
        format!("{bytes} B")
    }
}

/// Render a human-readable summary of a completed or dry-run `pr merge` execution.
#[must_use]
pub(crate) fn format_outcome(outcome: &MergePrOutcome) -> String {
    let old_short = &outcome.old_base_sha.as_str()[..9];
    let new_short = &outcome.new_head_sha.as_str()[..9];
    let anc = outcome.ancestor_summary;
    let push_args = build_bound_push_args(
        outcome.remote.as_str(),
        &outcome.base_branch,
        &outcome.old_base_sha,
        &outcome.head_branch,
        &outcome.new_head_sha,
        outcome.is_cross_repository,
    );
    let push_cmd = format!("git {}", push_args.join(" "));
    if outcome.dry_run {
        format!(
            "pr merge (dry-run): PR #{} ({}) verified for strict fast-forward\n  base: {}/{} ({old_short} -> {new_short})\n  head: {} ({})\n  checks: {} passed ({} required by branch rules)\n  review threads: 0 unresolved ({} total)\n  ancestors: {} checked ({} green, {} without a passing gate, {} with zero recorded checks)\n  push: {push_cmd}\n",
            outcome.pr_number,
            outcome.pr_url,
            outcome.remote,
            outcome.base_branch,
            outcome.head_branch,
            outcome.new_head_sha,
            outcome.passed_checks,
            outcome.required_checks,
            outcome.resolved_review_threads,
            anc.checked,
            anc.green,
            anc.no_passing_gate,
            anc.zero_check,
        )
    } else {
        let local_note = if outcome.local_branch_fast_forwarded {
            format!("fast-forwarded local `{}` to `{new_short}`", outcome.base_branch)
        } else {
            "left local checkout unchanged (not on a clean target base branch)".to_owned()
        };
        let mut rendered = format!(
            "pr merge: fast-forwarded PR #{} ({}) onto {}/{} ({old_short} -> {new_short})\n  head: {} ({})\n  checks: {} passed ({} required by branch rules)\n  review threads: 0 unresolved ({} total)\n  ancestors: {} checked ({} green, {} without a passing gate, {} with zero recorded checks)\n  local: {local_note}\n",
            outcome.pr_number,
            outcome.pr_url,
            outcome.remote,
            outcome.base_branch,
            outcome.head_branch,
            outcome.new_head_sha,
            outcome.passed_checks,
            outcome.required_checks,
            outcome.resolved_review_threads,
            anc.checked,
            anc.green,
            anc.no_passing_gate,
            anc.zero_check,
        );
        if let Some(branch) = &outcome.cleanup_report.removable_branch {
            let _ = writeln!(
                rendered,
                "  cleanup: local branch `{branch}` is now merged and removable"
            );
        }
        for wt in &outcome.cleanup_report.removable_worktrees {
            let _ = writeln!(
                rendered,
                "  cleanup: linked worktree `{}` is now merged (target/ footprint: {})",
                wt.path.display(),
                format_bytes_human(wt.target_bytes),
            );
        }
        rendered
    }
}

fn format_redacted_args(args: &[&str]) -> String {
    args.iter().map(|arg| redact_remote_url(arg)).collect::<Vec<_>>().join(" ")
}

pub(crate) fn check_command_output(
    program: &str,
    args: &[&str],
    output: CommandOutput,
) -> Result<String, String> {
    if !output.success() {
        let detail = if output.stderr.trim().is_empty() {
            output.stdout.trim()
        } else {
            output.stderr.trim()
        };
        return Err(format!(
            "`{program} {}` failed: {}",
            format_redacted_args(args),
            redact_urls_in_text(detail),
        ));
    }
    Ok(output.stdout)
}

pub(crate) fn run_checked(
    runner: &mut (impl CommandRunner + ?Sized),
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> Result<String, String> {
    let output = runner.run(program, args, cwd)?;
    check_command_output(program, args, output)
}

pub(crate) fn run_checked_with_timeout(
    runner: &mut impl CommandRunner,
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
) -> Result<String, String> {
    let output = runner.run_with_timeout(program, args, cwd, timeout)?;
    check_command_output(program, args, output)
}

pub(crate) fn run_checked_with_env(
    runner: &mut (impl CommandRunner + ?Sized),
    program: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, &str)],
) -> Result<String, String> {
    let output = runner.run_with_env(program, args, cwd, envs)?;
    check_command_output(program, args, output)
}

/// Parse and validate a GitHub `owner/repo` slug into a [`RepoSlug`].
pub(crate) fn parse_repo_slug(raw: &str) -> Result<RepoSlug, String> {
    RepoSlug::try_new(raw.to_owned())
        .map_err(|err| format!("invalid repository slug `{}`: {err}", raw.trim()))
}

pub(crate) fn parse_repo_nwo(raw: &str) -> Result<String, String> {
    parse_repo_slug(raw).map(RepoSlug::into_inner)
}

/// Redact embedded URL userinfo (`scheme://...@...`) and strip any `?query`
/// or `#fragment` before formatting error messages so tokens never leak to
/// logs or terminals even on malformed URLs.
#[must_use]
pub(crate) fn redact_remote_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let without_query = rest.split_once(['?', '#']).map_or(rest, |(before, _)| before);
        if let Some((_, tail)) = without_query.rsplit_once('@') {
            return format!("{scheme}://<redacted>@{tail}");
        }
        if rest.contains('@') {
            return format!("{scheme}://<redacted>");
        }
        return format!("{scheme}://{without_query}");
    }
    trimmed.to_owned()
}

/// Redact embedded URL userinfo and strip `?query`/`#fragment` across
/// arbitrary multi-line command output or error text so tokens never leak via
/// Git prompts (such as `could not read Password for 'https://<pat>@...'`).
#[must_use]
pub(crate) fn redact_urls_in_text(text: &str) -> String {
    EMBEDDED_URL_RE
        .replace_all(text, |caps: &regex_lite::Captures<'_>| redact_remote_url(&caps[0]))
        .into_owned()
}

/// Verify that a PR URL points to `https://github.com/<repo_nwo>/pull/<pr_number>`.
pub(crate) fn verify_pr_url_parts_match_repo(
    pr_number: PullRequestNumber,
    pr_url: &str,
    repo_nwo: &str,
) -> Result<(), String> {
    let expected_suffix = format!("/pull/{pr_number}");
    let url_repo = pr_url
        .strip_prefix("https://github.com/")
        .and_then(|rest| rest.strip_suffix(&expected_suffix));
    if url_repo.is_some_and(|slug| slug.eq_ignore_ascii_case(repo_nwo)) {
        return Ok(());
    }
    Err(format!(
        "PR #{pr_number} URL `{pr_url}` does not match repository `https://github.com/{repo_nwo}{expected_suffix}`; check `GH_REPO` and remote settings"
    ))
}

/// Verify that `snapshot.url` points to `https://github.com/<repo_nwo>/pull/<number>`,
/// binding `gh pr view` (which honours `GH_REPO`) to the same repository that
/// `gh repo view` and the Git remote resolved.
pub(crate) fn verify_pr_url_matches_repo(
    snapshot: &PullRequestSnapshot,
    repo_nwo: &str,
) -> Result<(), String> {
    verify_pr_url_parts_match_repo(snapshot.number, &snapshot.url, repo_nwo)
}

/// Parse a GitHub `owner/repo` slug from a `git remote` URL pointing at
/// `github.com`, failing closed for non-GitHub hosts, local paths, or malformed
/// paths without echoing embedded credentials.
pub(crate) fn parse_github_repo_slug_from_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let Some(caps) = GITHUB_REMOTE_URL_RE.captures(&lower) else {
        return Err(format!(
            "remote URL `{}` does not point to a supported `github.com` repository",
            redact_remote_url(trimmed)
        ));
    };
    let path = caps[1].trim_end_matches('/');
    let without_git = path.strip_suffix(".git").unwrap_or(path);
    parse_repo_nwo(without_git)
}

fn parse_single_remote_url(
    raw: &str,
    remote: &GitRemoteName,
    kind: &str,
) -> Result<String, String> {
    let without_eol = raw.strip_suffix("\r\n").or_else(|| raw.strip_suffix('\n')).unwrap_or(raw);
    if without_eol.is_empty() {
        return Err(format!("remote `{remote}` must have exactly one {kind} URL, found 0"));
    }
    let urls: Vec<&str> = without_eol.split('\n').collect();
    let [url] = urls.as_slice() else {
        return Err(format!(
            "remote `{remote}` must have exactly one {kind} URL, found {}",
            urls.len()
        ));
    };
    if url.trim() != *url {
        return Err(format!(
            "remote `{remote}` {kind} URL `{}` contains leading or trailing whitespace",
            redact_remote_url(url)
        ));
    }
    Ok((*url).to_owned())
}

pub(crate) const VERIFIED_REMOTE_SLOT: &str = "__symbiote_verified";

fn inherited_git_config_count(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok()).unwrap_or(0)
}

fn read_os_nonce_from(path: &Path) -> Result<[u8; 16], String> {
    let mut file = fs::File::open(path).map_err(|err| {
        format!("failed to open `{}` for remote binding nonce: {err}", path.display())
    })?;
    let mut bytes = [0u8; 16];
    file.read_exact(&mut bytes).map_err(|err| {
        format!("failed to read 16 random bytes from `{}`: {err}", path.display())
    })?;
    Ok(bytes)
}

fn format_nonce_hex(bytes: [u8; 16]) -> String {
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Run a Git subprocess against an ephemeral single-rewrite remote binding.
///
/// Every call draws a fresh 128-bit OS CSPRNG nonce from `/dev/urandom`, builds an
/// ephemeral alias `__symbiote_verified_<32-hex>` and URL token
/// `symbiote-verified-<32-hex>:`, substitutes `VERIFIED_REMOTE_SLOT` in `args`, and
/// maps `remote.<alias>.url = <token>`, `remote.<alias>.pushurl = <token>`, and
/// `url.<verified_url>.insteadOf = <token>` via `GIT_CONFIG_*` environment variables
/// appended after any inherited `GIT_CONFIG_COUNT` entries. Because Git applies
/// `url.*.insteadOf` at most once (picking the longest matching prefix), an explicit
/// `remote.<alias>.pushurl` suppresses `url.*.pushInsteadOf`, and each 128-bit draw
/// is fresh OS entropy, neither static chained `insteadOf` rules nor dynamic
/// `.git/config` / inherited `GIT_CONFIG_*` entries can predict or redirect the target,
/// and the parent `git` command's `argv` contains only the opaque alias.
fn run_with_verified_remote_from(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_url: &str,
    args: &[&str],
    entropy_path: &Path,
) -> Result<CommandOutput, String> {
    let nonce = format_nonce_hex(read_os_nonce_from(entropy_path)?);
    let alias = format!("__symbiote_verified_{nonce}");
    let token = format!("symbiote-verified-{nonce}:");
    let bound_args: Vec<&str> = args
        .iter()
        .map(|arg| if *arg == VERIFIED_REMOTE_SLOT { alias.as_str() } else { *arg })
        .collect();
    let base = inherited_git_config_count(std::env::var("GIT_CONFIG_COUNT").ok().as_deref());
    let count_str = base.saturating_add(3).to_string();
    let k0 = format!("GIT_CONFIG_KEY_{base}");
    let v0 = format!("GIT_CONFIG_VALUE_{base}");
    let k1 = format!("GIT_CONFIG_KEY_{}", base.saturating_add(1));
    let v1 = format!("GIT_CONFIG_VALUE_{}", base.saturating_add(1));
    let k2 = format!("GIT_CONFIG_KEY_{}", base.saturating_add(2));
    let v2 = format!("GIT_CONFIG_VALUE_{}", base.saturating_add(2));
    let url_key = format!("remote.{alias}.url");
    let pushurl_key = format!("remote.{alias}.pushurl");
    let instead_key = format!("url.{verified_url}.insteadOf");
    runner.run_with_env(
        "git",
        &bound_args,
        repo_root,
        &[
            ("GIT_CONFIG_COUNT", &count_str),
            (&k0, &url_key),
            (&v0, &token),
            (&k1, &pushurl_key),
            (&v1, &token),
            (&k2, &instead_key),
            (&v2, &token),
        ],
    )
}

pub(crate) fn run_with_verified_remote(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_url: &str,
    args: &[&str],
) -> Result<CommandOutput, String> {
    run_with_verified_remote_from(runner, repo_root, verified_url, args, Path::new("/dev/urandom"))
}

pub(crate) fn run_checked_with_verified_remote(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_url: &str,
    args: &[&str],
) -> Result<String, String> {
    let output = run_with_verified_remote(runner, repo_root, verified_url, args)?;
    check_command_output("git", args, output)
}

/// Verify that `remote`'s effective fetch and push URLs (after Git
/// `url.*.insteadOf` and `url.*.pushInsteadOf` resolution) are single,
/// identical, and point to the same GitHub repository that `gh` resolved
/// (`repo_nwo`). Returns the verified URL so subsequent remote operations can
/// bind an ephemeral `GIT_CONFIG_COUNT` remote alias without exposing URLs in
/// process arguments or re-reading mutable `remote.<name>.*` config.
pub(crate) fn verify_remote_matches_gh_repo(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    repo_nwo: &str,
) -> Result<String, String> {
    let fetch_raw =
        run_checked(runner, "git", &["remote", "get-url", "--all", remote.as_str()], repo_root)?;
    let fetch_url = parse_single_remote_url(&fetch_raw, remote, "fetch")?;
    let push_raw = run_checked(
        runner,
        "git",
        &["remote", "get-url", "--push", "--all", remote.as_str()],
        repo_root,
    )?;
    let push_url = parse_single_remote_url(&push_raw, remote, "push")?;
    if fetch_url != push_url {
        return Err(format!(
            "remote `{remote}` fetch URL `{}` differs from push URL `{}` (`remote.{remote}.pushurl`); refusing to check one repository and push to another",
            redact_remote_url(&fetch_url),
            redact_remote_url(&push_url),
        ));
    }
    let remote_slug = parse_github_repo_slug_from_url(&fetch_url)?;
    if !remote_slug.eq_ignore_ascii_case(repo_nwo) {
        return Err(format!(
            "remote `{remote}` (`{remote_slug}`) does not match GitHub repository `{repo_nwo}`"
        ));
    }
    Ok(fetch_url)
}

pub(crate) fn parse_fetched_sha(raw: &str, label: &str) -> Result<FullGitSha, String> {
    FullGitSha::try_new(raw.trim().to_ascii_lowercase()).map_err(|err| {
        format!("invalid commit SHA resolved for `{label}` (`{}`): {err}", raw.trim())
    })
}

fn is_git_ancestor(
    runner: &mut (impl CommandRunner + ?Sized),
    repo_root: &Path,
    ancestor: &FullGitSha,
    descendant: &FullGitSha,
) -> Result<bool, String> {
    let output = runner.run(
        "git",
        &[
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            descendant.as_str(),
        ],
        repo_root,
    )?;
    match output.status_code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("`git merge-base --is-ancestor` failed: {}", output.stderr.trim())),
    }
}

pub(crate) fn verify_fast_forward_ancestry(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    pr_number: PullRequestNumber,
    remote: &GitRemoteName,
    base_branch: &GitBranchName,
    old_base_sha: &FullGitSha,
    fetched_head_sha: &FullGitSha,
) -> Result<(), String> {
    if is_git_ancestor(runner, repo_root, old_base_sha, fetched_head_sha)? {
        Ok(())
    } else {
        Err(format!(
            "PR #{pr_number} head `{fetched_head_sha}` is not a fast-forward descendant of `{remote}/{base_branch}` (`{old_base_sha}`); merge `{base_branch}` into the PR branch first"
        ))
    }
}

/// Parse `git rev-list --merges --parents` output lines into `(commit, parents)` tuples.
fn parse_rev_list_parents_lines(
    raw: &str,
    min_parents: usize,
    label: &str,
) -> Result<Vec<(FullGitSha, Vec<FullGitSha>)>, String> {
    let mut rows = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(commit_raw) = parts.next() else {
            continue;
        };
        let commit = parse_fetched_sha(commit_raw, "commit")?;
        let mut parents = Vec::new();
        for parent_raw in parts {
            parents.push(parse_fetched_sha(parent_raw, "parent commit")?);
        }
        if parents.len() < min_parents {
            return Err(format!(
                "invalid `{label}` line `{}`: expected at least {min_parents} parent(s)",
                line.trim()
            ));
        }
        rows.push((commit, parents));
    }
    Ok(rows)
}

pub(crate) fn parse_merge_parents_lines(
    raw: &str,
) -> Result<Vec<(FullGitSha, Vec<FullGitSha>)>, String> {
    parse_rev_list_parents_lines(raw, 2, "git rev-list --merges --parents")
}

/// Parse newline-delimited full Git commit SHAs from `git rev-list`.
pub(crate) fn parse_commit_sha_lines(raw: &str) -> Result<Vec<FullGitSha>, String> {
    let mut commits = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        commits.push(parse_fetched_sha(trimmed, "ancestor commit")?);
    }
    Ok(commits)
}

/// Parsed remote base branch, pull request head, and optional PR branch SHAs
/// from `git ls-remote`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedPrePushRefs {
    pub(crate) base: Option<FullGitSha>,
    pub(crate) pr_head: Option<FullGitSha>,
    pub(crate) pr_branch: Option<FullGitSha>,
}

fn is_valid_ls_remote_refname(raw: &str) -> bool {
    let name = raw.strip_suffix("^{}").unwrap_or(raw);
    if name.is_empty()
        || name == "@"
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("//")
        || name.contains("..")
        || name.contains("@{")
    {
        return false;
    }
    if name.chars().any(|ch| {
        ch.is_ascii_control()
            || ch.is_ascii_whitespace()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return false;
    }
    name.split('/').all(|part| !part.starts_with('.') && part.strip_suffix(".lock").is_none())
}

/// Parse exact `<40-hex-sha>\t<refname>` entries from
/// `git ls-remote <remote> <base_ref> <pr_head_ref> [<pr_branch_ref>]`.
///
/// Matches target refs by exact full ref name in any order, skips other
/// well-formed Git refs (including valid UTF-8 refs such as
/// `refs/heads/é/refs/heads/main` and C1 UTF-8 bytes accepted by
/// `git check-ref-format`) that `git ls-remote` suffix matching may return,
/// accepts `\n` or `\r\n` line endings, and fails closed on blank lines,
/// space-separated or whitespace-padded lines, repeated tabs, invalid refnames
/// (such as `..`, trailing `.`, or ASCII control chars), invalid SHAs, or
/// duplicate target entries.
pub(crate) fn parse_pre_push_ls_remote(
    raw: &str,
    base_ref: &str,
    pr_head_ref: &str,
    pr_branch_ref: Option<&str>,
) -> Result<ObservedPrePushRefs, String> {
    let mut base: Option<FullGitSha> = None;
    let mut pr_head: Option<FullGitSha> = None;
    let mut pr_branch: Option<FullGitSha> = None;

    for line in raw.lines() {
        let Some((sha_raw, ref_name)) = line.split_once('\t') else {
            return Err(format!(
                "`git ls-remote` returned malformed line {line:?}: expected `<40-hex-sha>\\t<refname>`"
            ));
        };
        if !is_valid_ls_remote_refname(ref_name) {
            return Err(format!(
                "`git ls-remote` returned invalid refname {ref_name:?} in line {line:?}"
            ));
        }
        let sha = FullGitSha::try_new(sha_raw.to_ascii_lowercase()).map_err(|err| {
            format!("invalid commit SHA resolved for `{ref_name}` (`{sha_raw}`): {err}")
        })?;

        if ref_name == base_ref {
            if base.is_some() {
                return Err(format!("`git ls-remote` returned duplicate ref `{base_ref}`"));
            }
            base = Some(sha);
        } else if ref_name == pr_head_ref {
            if pr_head.is_some() {
                return Err(format!("`git ls-remote` returned duplicate ref `{pr_head_ref}`"));
            }
            pr_head = Some(sha);
        } else if pr_branch_ref == Some(ref_name) {
            if pr_branch.is_some() {
                return Err(format!("`git ls-remote` returned duplicate ref `{ref_name}`"));
            }
            pr_branch = Some(sha);
        }
    }

    Ok(ObservedPrePushRefs { base, pr_head, pr_branch })
}

fn parse_commit_check_runs(
    label: &str,
    check_runs_json: &str,
) -> Result<Vec<RawCommitCheckRuns>, String> {
    parse_paginated_json_pages(check_runs_json, &format!("GitHub check-runs JSON for {label}"))
}

fn check_run_row_count(label: &str, pages: &[RawCommitCheckRuns]) -> Result<(), String> {
    if let Some(expected) = pages.iter().filter_map(|page| page.total_count).max() {
        let seen_ids: BTreeSet<u64> =
            pages.iter().flat_map(|page| &page.check_runs).filter_map(|run| run.id).collect();
        if seen_ids.len() < expected {
            return Err(format!(
                "paginated GitHub check-runs response for {label} is incomplete: observed {} distinct check-run IDs, expected at least {expected}",
                seen_ids.len(),
            ));
        }
    }
    Ok(())
}

fn parse_commit_statuses(
    label: &str,
    status_json: &str,
) -> Result<Vec<RawCommitCombinedStatus>, String> {
    parse_paginated_json_pages(status_json, &format!("GitHub combined status JSON for {label}"))
}

fn check_status_row_count(label: &str, pages: &[RawCommitCombinedStatus]) -> Result<(), String> {
    if let Some(expected) = pages.iter().filter_map(|page| page.total_count).max() {
        let contexts: BTreeSet<_> = pages
            .iter()
            .flat_map(|page| &page.statuses)
            .map(|status| status.context.trim())
            .collect();
        if contexts.len() < expected {
            return Err(format!(
                "paginated GitHub combined status response for {label} is incomplete: observed {} distinct status contexts, expected at least {expected}",
                contexts.len(),
            ));
        }
    }
    Ok(())
}

fn combined_status_states(pages: &[RawCommitCombinedStatus]) -> impl Iterator<Item = &str> {
    let has_statuses = pages.iter().any(|page| !page.statuses.is_empty());
    pages.iter().filter_map(move |page| {
        let state = page.state.as_deref()?.trim();
        // GitHub reports pending even when no commit statuses have been posted.
        (has_statuses || !state.eq_ignore_ascii_case("pending")).then_some(state)
    })
}

/// Validate all recorded checks on an ancestor commit. The feature head of an
/// integration merge must also satisfy the target branch's required checks.
pub(crate) fn validate_ancestor_commit_checks(
    commit: &FullGitSha,
    check_runs_json: &str,
    status_json: &str,
    feature_required_checks: Option<&BTreeSet<String>>,
) -> Result<AncestorCheckOutcome, String> {
    let label = format!("ancestor `{commit}`");
    let run_pages = parse_commit_check_runs(&label, check_runs_json)?;
    let status_pages = parse_commit_statuses(&label, status_json)?;

    check_run_row_count(&label, &run_pages)?;
    let check_runs: Vec<RawCommitCheckRun> =
        run_pages.into_iter().flat_map(|page| page.check_runs).collect();
    let expected_total_statuses = status_pages.iter().filter_map(|page| page.total_count).max();
    let aggregate_states: Vec<String> =
        status_pages.iter().filter_map(|page| page.state.clone()).collect();
    let statuses: Vec<RawCommitStatus> =
        status_pages.into_iter().flat_map(|page| page.statuses).collect();
    let has_recorded_statuses =
        !statuses.is_empty() || expected_total_statuses.is_some_and(|total| total > 0);
    let mut passing_on_ancestor = BTreeSet::new();
    for run in &check_runs {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        if classify_check_run_outcome(status, conclusion) == CheckRunOutcomeClass::CompletedSuccess
        {
            passing_on_ancestor.insert(name);
        }
    }
    for run in &check_runs {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        let outcome = classify_check_run_outcome(status, conclusion);
        let role = classify_check_run_role(name);
        if decide_ancestor_check_run(outcome, role) == AncestorCheckRunDecision::Reject {
            return Err(format!(
                "blocking ancestor commit `{commit}`: check run `{name}` is `{status}`/`{conclusion}` (all recorded ancestor builds must pass before merging). {CI_RECOVERY}"
            ));
        }
    }

    passing_on_ancestor
        .retain(|name| classify_check_run_role(name) != CheckRunRole::FailFastHelper);
    for status in &statuses {
        let context = status.context.trim();
        let state = status.state.trim();
        if !state.eq_ignore_ascii_case("success") {
            return Err(format!(
                "blocking ancestor commit `{commit}`: status `{context}` is `{state}` (all recorded ancestor builds must pass before merging). {CI_RECOVERY}"
            ));
        }
        if classify_check_run_role(context) != CheckRunRole::FailFastHelper {
            passing_on_ancestor.insert(context);
        }
    }
    for state in &aggregate_states {
        let trimmed = state.trim();
        let is_empty_pending = !has_recorded_statuses && trimmed.eq_ignore_ascii_case("pending");
        if !trimmed.eq_ignore_ascii_case("success") && !is_empty_pending {
            return Err(format!(
                "blocking ancestor commit `{commit}`: combined GitHub commit status is `{trimmed}` (expected `success`). {CI_RECOVERY}"
            ));
        }
    }

    if let Some(required_checks) = feature_required_checks {
        verify_feature_head_checks(commit, required_checks, &passing_on_ancestor)?;
    }

    if check_runs.is_empty() && statuses.is_empty() {
        Ok(AncestorCheckOutcome::ZeroChecks)
    } else if !passing_on_ancestor.is_empty() {
        Ok(AncestorCheckOutcome::Green)
    } else {
        Ok(AncestorCheckOutcome::NoPassingGate)
    }
}

const FEATURE_HEAD_RECOVERY: &str = "Push this commit alone as the head of the pull request, wait until it passes, and only then push the merge commit.";

fn verify_feature_head_checks(
    commit: &FullGitSha,
    required_checks: &BTreeSet<String>,
    passing_checks: &BTreeSet<&str>,
) -> Result<(), String> {
    if required_checks.is_empty() && passing_checks.is_empty() {
        return Err(format!(
            "feature head `{commit}` has no passing checks. {FEATURE_HEAD_RECOVERY}"
        ));
    }
    let missing: Vec<&str> = required_checks
        .iter()
        .map(String::as_str)
        .filter(|required| !passing_checks.contains(required))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "feature head `{commit}` is missing passing required check(s): `{}`. {FEATURE_HEAD_RECOVERY}",
            missing.join("`, `")
        ))
    }
}

fn reject_shallow_repository(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
) -> Result<(), String> {
    let shallow = run_checked(runner, "git", &["rev-parse", "--is-shallow-repository"], repo_root)?;
    match shallow.trim() {
        "false" => Ok(()),
        "true" => Err(
            "repository is a shallow clone (`git rev-parse --is-shallow-repository` returned `true`); unshallow before verifying merge topology and ancestors"
                .to_owned(),
        ),
        other => Err(format!(
            "unexpected output from `git rev-parse --is-shallow-repository`: `{other}`"
        )),
    }
}

pub(crate) fn verify_minimal_dag_merge_topology(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    base_label: &str,
    old_base_sha: &FullGitSha,
    fetched_head_sha: &FullGitSha,
) -> Result<Option<FullGitSha>, String> {
    reject_shallow_repository(runner, repo_root)?;
    let range = format!("{old_base_sha}..{fetched_head_sha}");
    let out = run_checked(
        runner,
        "git",
        &["--no-replace-objects", "rev-list", "--merges", "--parents", &range],
        repo_root,
    )?;
    let merges = parse_merge_parents_lines(&out)?;
    if merges.is_empty() {
        return Ok(None);
    }

    let first_parent_out = run_checked(
        runner,
        "git",
        &["--no-replace-objects", "rev-list", "--first-parent", old_base_sha.as_str()],
        repo_root,
    )?;
    let base_first_parents: BTreeSet<FullGitSha> =
        parse_commit_sha_lines(&first_parent_out)?.into_iter().collect();
    if !base_first_parents.contains(old_base_sha) {
        return Err(format!(
            "`git rev-list --first-parent {old_base_sha}` did not include `{base_label}` (`{old_base_sha}`)"
        ));
    }

    let head_first_parent_out = run_checked(
        runner,
        "git",
        &["--no-replace-objects", "rev-list", "--first-parent", "--parents", &range],
        repo_root,
    )?;
    let head_first_parent_chain = parse_rev_list_parents_lines(
        &head_first_parent_out,
        1,
        "git rev-list --first-parent --parents",
    )?;
    let Some((_, last_parents)) = head_first_parent_chain.last() else {
        return Err(format!(
            "`git rev-list --first-parent --parents {range}` returned no commits despite merges in range"
        ));
    };
    if last_parents[0] != *old_base_sha {
        return Err(format!(
            "target-base foxtrot in `{range}`: `{base_label}` (`{old_base_sha}`) does not lie on the first-parent chain of `{fetched_head_sha}` (chain ends at first parent `{}`); keep `{base_label}` as first parent `[{base_label}, feature_head]` (if a joined prerequisite already landed on `{base_label}` by fast-forward, replay the feature commits onto `{base_label}`)",
            last_parents[0],
        ));
    }

    let mut feature_head = None;
    for (commit, parents) in &merges {
        if *commit == *fetched_head_sha && parents.len() != 2 {
            return Err(format!(
                "merge commit HEAD `{commit}` has {} parents; expected exact 2-parent merge commit `[{base_label}, feature_head]`",
                parents.len(),
            ));
        }
        for (idx_a, parent_a) in parents.iter().enumerate() {
            for (idx_b, parent_b) in parents.iter().enumerate() {
                if idx_a != idx_b && is_git_ancestor(runner, repo_root, parent_a, parent_b)? {
                    return Err(format!(
                        "redundant merge commit `{commit}`: parent `{parent_a}` is already an ancestor of parent `{parent_b}`",
                    ));
                }
            }
        }
        for extra_parent in &parents[1..] {
            if base_first_parents.contains(extra_parent) {
                return Err(format!(
                    "target-base foxtrot merge commit `{commit}` pulls target-base ancestor `{extra_parent}` (on first-parent of `{base_label}` `{old_base_sha}`) in as non-first parent; keep `{base_label}` as first parent `[{base_label}, feature_head]` (if a joined prerequisite already landed on `{base_label}` by fast-forward, replay the feature commits onto `{base_label}`)",
                ));
            }
        }
        if *commit == *fetched_head_sha {
            if parents[0] != *old_base_sha {
                return Err(format!(
                    "merge commit HEAD `{fetched_head_sha}` has first parent `{}`, expected `{base_label}` (`{old_base_sha}`); avoid foxtrot or unlanded queue merges, or reset to `{base_label}` and re-merge",
                    parents[0],
                ));
            }
            feature_head = Some(parents[1].clone());
        } else if base_first_parents.contains(&parents[0]) {
            return Err(format!(
                "stacked, chained-queue, or buried target-base merge commit `{commit}` merges target-base ancestor `{}` as first parent below HEAD `{fetched_head_sha}`; discard stale or unlanded queue merges and create a single `[{base_label}, feature_head]` merge at HEAD instead",
                parents[0],
            ));
        }
    }
    Ok(feature_head)
}

fn read_commit_checks(
    runner: &mut impl CommandRunner,
    cwd: &Path,
    repo: &str,
    commit: &FullGitSha,
) -> Result<(String, String), String> {
    let check_runs = format!("repos/{repo}/commits/{commit}/check-runs?per_page=100");
    let statuses = format!("repos/{repo}/commits/{commit}/status?per_page=100");
    let runs = run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--hostname", "github.com", &check_runs],
        cwd,
    )?;
    let statuses = run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--hostname", "github.com", &statuses],
        cwd,
    )?;
    Ok((runs, statuses))
}

fn verify_ancestor_builds_passing(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    old_base_sha: &FullGitSha,
    fetched_head_sha: &FullGitSha,
    feature_head_checks: Option<(&FullGitSha, &BTreeSet<String>)>,
) -> Result<AncestorVerificationSummary, String> {
    let range = format!("{old_base_sha}..{fetched_head_sha}");
    let rev_list_out =
        run_checked(runner, "git", &["--no-replace-objects", "rev-list", &range], repo_root)?;
    let range_commits = parse_commit_sha_lines(&rev_list_out)?;

    if let Some((feature_head, _)) = feature_head_checks
        && !range_commits.contains(feature_head)
    {
        return Err(format!(
            "`git rev-list {range}` did not include feature head `{feature_head}`"
        ));
    }
    let ancestors = std::iter::once(old_base_sha)
        .chain(range_commits.iter().filter(|sha| *sha != fetched_head_sha));

    let mut summary = AncestorVerificationSummary::default();
    for ancestor in ancestors {
        let (check_runs_json, status_json) =
            read_commit_checks(runner, repo_root, repo_nwo, ancestor)?;
        let required_checks = feature_head_checks
            .filter(|(feature_head, _)| *feature_head == ancestor)
            .map(|(_, required_checks)| required_checks);
        let outcome = validate_ancestor_commit_checks(
            ancestor,
            &check_runs_json,
            &status_json,
            required_checks,
        )?;
        summary.checked += 1;
        match outcome {
            AncestorCheckOutcome::Green => summary.green += 1,
            AncestorCheckOutcome::NoPassingGate => summary.no_passing_gate += 1,
            AncestorCheckOutcome::ZeroChecks => summary.zero_check += 1,
        }
    }
    Ok(summary)
}

pub(crate) mod pre_push_gate {
    use std::path::Path;

    use crate::domain::{
        FullGitSha, GitBranchName, GitRemoteName, PrePushDecision, PrePushRefStatus,
        PullRequestNumber, RepoSlug, decide_pre_push,
    };

    use super::{
        CommandRunner, ObservedPrePushRefs, VERIFIED_REMOTE_SLOT, ZeroUnresolvedReviewThreads,
        build_bound_push_args, format_redacted_args, parse_pre_push_ls_remote, redact_urls_in_text,
        run_checked_with_verified_remote, run_with_verified_remote,
    };

    /// Sealed single-use witness proving the remote base ref, PR head ref,
    /// zero unresolved review threads, and (for same-repository PRs) PR branch
    /// ref matched their verified commit SHAs right before pushing with explicit
    /// `--force-with-lease`, `--porcelain`, `--no-follow-tags`, and
    /// `<SHA>^{commit}` bindings through the verified single-rewrite remote.
    pub(crate) struct VerifiedPrePushRefs<'a> {
        repo_root: &'a Path,
        verified_url: String,
        base_label: String,
        base_refspec: String,
        push_args: Vec<String>,
        _review_threads: ZeroUnresolvedReviewThreads,
    }

    fn ref_status<'a>(
        observed: Option<&'a FullGitSha>,
        expected: &'a FullGitSha,
    ) -> (PrePushRefStatus, &'a FullGitSha) {
        match observed {
            None => (PrePushRefStatus::Missing, expected),
            Some(actual) if actual == expected => (PrePushRefStatus::Matched, expected),
            Some(actual) => (PrePushRefStatus::Changed, actual),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "authorization binds verified URL, base, PR head, and optional PR branch SHAs"
    )]
    fn authorize_pre_push_refs<'a>(
        repo_root: &'a Path,
        remote: &GitRemoteName,
        expected_repo: &RepoSlug,
        verified_url: &str,
        base_branch: &GitBranchName,
        head_branch: &GitBranchName,
        is_cross_repository: bool,
        pr_number: PullRequestNumber,
        expected_base_sha: &FullGitSha,
        expected_head_sha: &FullGitSha,
        observed: &ObservedPrePushRefs,
        review_threads: ZeroUnresolvedReviewThreads,
    ) -> Result<VerifiedPrePushRefs<'a>, String> {
        if review_threads.repo() != expected_repo {
            return Err(format!(
                "pre-push review-thread witness was bound to repository `{}`, not `{expected_repo}`",
                review_threads.repo(),
            ));
        }
        if review_threads.pr_number() != pr_number {
            return Err(format!(
                "pre-push review-thread witness was bound to PR #{}, not PR #{pr_number}",
                review_threads.pr_number(),
            ));
        }
        let (base_status, current_base) = ref_status(observed.base.as_ref(), expected_base_sha);
        let (pr_head_status, current_head) =
            ref_status(observed.pr_head.as_ref(), expected_head_sha);

        let base_label = format!("{remote}/{base_branch}");
        let base_ref = format!("refs/heads/{base_branch}");
        let pr_head_ref = format!("refs/pull/{pr_number}/head");

        match decide_pre_push(base_status, pr_head_status) {
            PrePushDecision::AllowPush => {}
            PrePushDecision::BaseMissing => {
                return Err(format!(
                    "`git ls-remote` returned no ref for PR #{pr_number} base `{base_label}` (`{base_ref}`)"
                ));
            }
            PrePushDecision::BaseChanged => {
                return Err(format!(
                    "PR #{pr_number} base `{base_label}` moved from `{expected_base_sha}` to `{current_base}` during verification. Reset or re-merge onto `{current_base}` and run CI again before you push."
                ));
            }
            PrePushDecision::PrHeadMissing => {
                return Err(format!(
                    "`git ls-remote` returned no ref for PR #{pr_number} head (`{pr_head_ref}`)"
                ));
            }
            PrePushDecision::PrHeadChanged => {
                return Err(format!(
                    "PR #{pr_number} has a new head `{current_head}` (expected `{expected_head_sha}` at `{pr_head_ref}`). When its checks pass, run `cargo xtask pr merge {pr_number} --base {base_branch} --remote {remote}` again."
                ));
            }
        }

        if !is_cross_repository {
            let pr_branch_ref = format!("refs/heads/{head_branch}");
            let (pr_branch_status, current_branch) =
                ref_status(observed.pr_branch.as_ref(), expected_head_sha);
            match pr_branch_status {
                PrePushRefStatus::Matched => {}
                PrePushRefStatus::Missing => {
                    return Err(format!(
                        "`git ls-remote` returned no ref for PR #{pr_number} branch `{remote}/{head_branch}` (`{pr_branch_ref}`); refusing to create or move a missing PR branch"
                    ));
                }
                PrePushRefStatus::Changed => {
                    return Err(format!(
                        "PR #{pr_number} branch `{remote}/{head_branch}` moved from `{expected_head_sha}` to `{current_branch}` during verification. When its checks pass, run `cargo xtask pr merge {pr_number} --base {base_branch} --remote {remote}` again."
                    ));
                }
            }
        }

        let base_refspec = format!("{expected_head_sha}^{{commit}}:{base_ref}");
        let push_args = build_bound_push_args(
            VERIFIED_REMOTE_SLOT,
            base_branch,
            expected_base_sha,
            head_branch,
            expected_head_sha,
            is_cross_repository,
        );
        Ok(VerifiedPrePushRefs {
            repo_root,
            verified_url: verified_url.to_owned(),
            base_label,
            base_refspec,
            push_args,
            _review_threads: review_threads,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "pre-push verification queries and binds verified URL, base, PR head, optional PR branch refs, and review-thread witness"
    )]
    pub(crate) fn verify_remote_refs_before_push<'a>(
        runner: &mut impl CommandRunner,
        repo_root: &'a Path,
        remote: &GitRemoteName,
        expected_repo: &RepoSlug,
        verified_url: &str,
        base_branch: &GitBranchName,
        head_branch: &GitBranchName,
        is_cross_repository: bool,
        pr_number: PullRequestNumber,
        expected_base_sha: &FullGitSha,
        expected_head_sha: &FullGitSha,
        review_threads: ZeroUnresolvedReviewThreads,
    ) -> Result<VerifiedPrePushRefs<'a>, String> {
        let base_ref = format!("refs/heads/{base_branch}");
        let pr_head_ref = format!("refs/pull/{pr_number}/head");
        let pr_branch_ref =
            if is_cross_repository { None } else { Some(format!("refs/heads/{head_branch}")) };
        let mut ls_args = vec!["ls-remote", VERIFIED_REMOTE_SLOT, &base_ref, &pr_head_ref];
        if let Some(branch_ref) = pr_branch_ref.as_deref() {
            ls_args.push(branch_ref);
        }
        let out = run_checked_with_verified_remote(runner, repo_root, verified_url, &ls_args)?;
        let observed =
            parse_pre_push_ls_remote(&out, &base_ref, &pr_head_ref, pr_branch_ref.as_deref())?;
        authorize_pre_push_refs(
            repo_root,
            remote,
            expected_repo,
            verified_url,
            base_branch,
            head_branch,
            is_cross_repository,
            pr_number,
            expected_base_sha,
            expected_head_sha,
            &observed,
            review_threads,
        )
    }

    impl VerifiedPrePushRefs<'_> {
        pub(crate) fn push(self, runner: &mut impl CommandRunner) -> Result<(), String> {
            let Self {
                repo_root,
                verified_url,
                base_label,
                base_refspec,
                push_args,
                _review_threads,
            } = self;
            let arg_refs: Vec<&str> = push_args.iter().map(String::as_str).collect();
            let output = run_with_verified_remote(runner, repo_root, &verified_url, &arg_refs)?;
            if !output.success() {
                let stdout = output.stdout.trim();
                let stderr = output.stderr.trim();
                let detail = match (stdout.is_empty(), stderr.is_empty()) {
                    (false, false) => format!("{stderr}\n{stdout}"),
                    (false, true) => stdout.to_owned(),
                    (true, _) => stderr.to_owned(),
                };
                return Err(format!(
                    "`git {}` failed: {}",
                    format_redacted_args(&arg_refs),
                    redact_urls_in_text(&detail),
                ));
            }
            let expected_ff_prefix = format!(" \t{base_refspec}\t");
            if !output.stdout.lines().any(|line| line.starts_with(&expected_ff_prefix)) {
                return Err(format!(
                    "`git push` did not fast-forward `{base_label}` (`{base_refspec}`); remote base may have already moved before the push completed"
                ));
            }
            Ok(())
        }
    }
}

fn sync_local_checkout_if_on_clean_base(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    verified_url: &str,
    base_branch: &GitBranchName,
    new_head_sha: &FullGitSha,
) -> Result<bool, String> {
    let refspec = format!("+refs/heads/{base_branch}:refs/remotes/{remote}/{base_branch}");
    drop(run_checked_with_verified_remote(
        runner,
        repo_root,
        verified_url,
        &["fetch", "--no-tags", VERIFIED_REMOTE_SLOT, &refspec],
    )?);
    let branch_out =
        runner.run("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], repo_root)?;
    if !branch_out.success() || branch_out.stdout.trim() != base_branch.as_str() {
        return Ok(false);
    }
    let status_out = run_checked(
        runner,
        "git",
        &["status", "--porcelain", "--untracked-files=normal"],
        repo_root,
    )?;
    if !status_out.trim().is_empty() {
        return Ok(false);
    }
    drop(run_checked(runner, "git", &["merge", "--ff-only", new_head_sha.as_str()], repo_root)?);
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeListEntry {
    path: PathBuf,
    head_sha: Option<FullGitSha>,
    branch_ref: Option<String>,
}

fn parse_worktree_list_porcelain(raw: &str) -> Vec<WorktreeListEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeListEntry> = None;
    for line in raw.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeListEntry {
                path: PathBuf::from(path),
                head_sha: None,
                branch_ref: None,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(sha) = line.strip_prefix("HEAD ") {
                entry.head_sha = FullGitSha::try_new(sha.trim().to_ascii_lowercase()).ok();
            } else if let Some(branch) = line.strip_prefix("branch ") {
                entry.branch_ref = Some(branch.trim().to_owned());
            }
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

fn dir_size_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
                stack.push(entry.path());
            }
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn normalized_worktree_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Fail-soft post-merge inspection reporting now-removable local merged branch,
/// linked worktrees, and their `target/` + `xtask/target/` disk footprint.
///
/// Only clean linked worktrees (never `repo_root`, never any worktree on
/// `base_branch`, never dirty worktrees, and never branches with unmerged
/// commits beyond `new_head_sha`) are reported as removable.
pub(crate) fn inspect_post_merge_cleanup(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    base_branch: &GitBranchName,
    head_branch: &GitBranchName,
    is_cross_repository: bool,
    new_head_sha: &FullGitSha,
) -> PostMergeCleanupReport {
    let mut report = PostMergeCleanupReport::default();
    let same_repo_feature = !is_cross_repository && head_branch != base_branch;
    let head_ref = format!("refs/heads/{head_branch}");
    let base_ref = format!("refs/heads/{base_branch}");
    if same_repo_feature
        && let Ok(out) =
            runner.run("git", &["rev-parse", "--verify", "--quiet", &head_ref], repo_root)
        && out.success()
        && let Ok(branch_sha) = FullGitSha::try_new(out.stdout.trim().to_ascii_lowercase())
        && (branch_sha == *new_head_sha
            || is_git_ancestor(runner, repo_root, &branch_sha, new_head_sha).is_ok_and(|ok| ok))
    {
        report.removable_branch = Some(head_branch.clone());
    }

    let normalized_root = normalized_worktree_path(repo_root);
    if let Ok(wt_out) = runner.run("git", &["worktree", "list", "--porcelain"], repo_root)
        && wt_out.success()
    {
        for entry in parse_worktree_list_porcelain(&wt_out.stdout).into_iter().skip(1) {
            if normalized_worktree_path(&entry.path) == normalized_root
                || entry.branch_ref.as_deref() == Some(&base_ref)
            {
                continue;
            }
            let Some(wt_head) = &entry.head_sha else {
                continue;
            };
            let matches_feature_branch =
                same_repo_feature && entry.branch_ref.as_deref() == Some(&head_ref);
            let matches_detached_head = entry.branch_ref.is_none() && wt_head == new_head_sha;
            if !(matches_feature_branch || matches_detached_head) {
                continue;
            }
            let head_is_merged = wt_head == new_head_sha
                || is_git_ancestor(runner, repo_root, wt_head, new_head_sha).is_ok_and(|ok| ok);
            if !head_is_merged {
                continue;
            }
            if let Ok(status_out) = runner.run(
                "git",
                &["status", "--porcelain", "--untracked-files=normal"],
                &entry.path,
            ) && status_out.success()
                && status_out.stdout.trim().is_empty()
            {
                let target_bytes = dir_size_bytes(&entry.path.join("target"))
                    .saturating_add(dir_size_bytes(&entry.path.join("xtask").join("target")));
                report
                    .removable_worktrees
                    .push(RemovableMergedWorktree { path: entry.path, target_bytes });
            }
        }
    }
    report
}

/// Request to prepare or refresh a single `[X, F]` integration candidate commit
/// without mutating the working tree or rebasing `F`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrepareCandidateRequest {
    /// Any target commit SHA `X` (such as `origin/main` or a prior PR's queue commit `Q1`).
    pub(crate) target_sha: FullGitSha,
    /// Human-readable label for `X` used in the canonical merge subject (`Merge <branch> onto <label>`).
    pub(crate) target_label: String,
    /// Feature branch head SHA `F`.
    pub(crate) feature_head_sha: FullGitSha,
    /// Feature branch name used in the canonical merge subject.
    pub(crate) head_branch: GitBranchName,
    /// Required `plan.yaml` task ID emitted as a `Task:` trailer so the generated
    /// integration merge commit satisfies `cargo xtask commit-msg --candidate`.
    pub(crate) task_id: TaskId,
}

/// Result of preparing a single `[X, F]` integration candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrepareCandidateOutcome {
    /// `F` already contains `X`; no merge commit is needed and `F` is the candidate.
    FeatureAlreadyContainsTarget { candidate_sha: FullGitSha },
    /// `X` already contains `F`; feature is already integrated and no merge commit should be created.
    TargetAlreadyContainsFeature { target_sha: FullGitSha },
    /// Created a new non-destructive merge commit `C` with parents `[X, F]`.
    MergeCommitCreated { candidate_sha: FullGitSha },
    /// Merging `X` and `F` conflicted; stopped naming the exact conflicting files.
    Conflict { conflicting_files: Vec<String> },
}

/// Parse conflicting file paths from `git merge-tree --write-tree --name-only -z`
/// exit-1 stdout (`<tree-oid>\0<file1>\0<file2>\0\0<informational messages...>`).
pub(crate) fn parse_merge_tree_conflicts(raw_stdout: &str) -> Result<Vec<String>, String> {
    let header_and_paths = raw_stdout.split_once("\0\0").map_or(raw_stdout, |(before, _)| before);
    let mut parts = header_and_paths.split('\0');
    let raw_tree = parts.next().unwrap_or("");
    drop(parse_fetched_sha(raw_tree, "merge-tree conflict tree")?);
    let files: BTreeSet<String> =
        parts.filter(|path| !path.is_empty()).map(str::to_owned).collect();
    if files.is_empty() {
        return Err(
            "`git merge-tree` reported conflicts but listed no conflicting files".to_owned()
        );
    }
    Ok(files.into_iter().collect())
}

fn read_max_commit_timestamp(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    sha_a: &FullGitSha,
    sha_b: &FullGitSha,
) -> Result<i64, String> {
    let out = run_checked(
        runner,
        "git",
        &[
            "--no-replace-objects",
            "show",
            "-s",
            "--encoding=UTF-8",
            "--no-show-signature",
            "--format=%ct",
            sha_a.as_str(),
            sha_b.as_str(),
        ],
        repo_root,
    )?;
    let mut max_ts: Option<i64> = None;
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ts = trimmed
            .parse::<i64>()
            .map_err(|err| format!("invalid commit timestamp `{trimmed}`: {err}"))?;
        max_ts = Some(max_ts.map_or(ts, |prev| prev.max(ts)));
    }
    max_ts.ok_or_else(|| "failed to read parent commit timestamps".to_owned())
}

fn current_unix_timestamp() -> i64 {
    #[expect(
        clippy::disallowed_methods,
        reason = "xtask CLI helper timestamps new integration merge commits in UTC"
    )]
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(i64::MAX)
}

fn load_plan_task_ids_from_git_tree(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    tree_ref: &str,
) -> Result<BTreeSet<TaskId>, String> {
    let plan_spec = format!("{tree_ref}:plan.yaml");
    let plan_yaml =
        run_checked(runner, "git", &["--no-replace-objects", "show", &plan_spec], repo_root)?;
    let mut ids = BTreeSet::new();
    crate::commit_msg::parse_task_ids_from_manifest(&plan_spec, &plan_yaml, &mut ids)?;
    let archive_entry = run_checked(
        runner,
        "git",
        &[
            "--no-replace-objects",
            "ls-tree",
            "--name-only",
            tree_ref,
            "--",
            "docs/plan-archive.yaml",
        ],
        repo_root,
    )?;
    if !archive_entry.trim().is_empty() {
        let archive_spec = format!("{tree_ref}:docs/plan-archive.yaml");
        let archive_yaml = run_checked(
            runner,
            "git",
            &["--no-replace-objects", "show", &archive_spec],
            repo_root,
        )?;
        crate::commit_msg::parse_task_ids_from_manifest(&archive_spec, &archive_yaml, &mut ids)?;
    }
    Ok(ids)
}

fn verify_task_id_in_git_tree(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    tree_ref: &str,
    task_id: &TaskId,
) -> Result<BTreeSet<TaskId>, String> {
    let valid_tasks = load_plan_task_ids_from_git_tree(runner, repo_root, tree_ref)?;
    if !valid_tasks.contains(task_id) {
        return Err(format!(
            "task `{}` is not listed in `{tree_ref}:plan.yaml` or `{tree_ref}:docs/plan-archive.yaml`",
            task_id.as_str(),
        ));
    }
    Ok(valid_tasks)
}

fn commit_integration_tree(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    tree_sha: &FullGitSha,
    target_sha: &FullGitSha,
    feature_head_sha: &FullGitSha,
    message: &str,
) -> Result<FullGitSha, String> {
    let max_parent_ts = read_max_commit_timestamp(runner, repo_root, target_sha, feature_head_sha)?;
    let commit_ts = max_parent_ts.saturating_add(1).max(current_unix_timestamp());
    let git_date = format!("@{commit_ts} +0000");
    let commit_out = runner.run_with_env(
        "git",
        &[
            "commit-tree",
            tree_sha.as_str(),
            "-p",
            target_sha.as_str(),
            "-p",
            feature_head_sha.as_str(),
            "-m",
            message,
        ],
        repo_root,
        &[("GIT_AUTHOR_DATE", &git_date), ("GIT_COMMITTER_DATE", &git_date)],
    )?;
    let commit_stdout = check_command_output(
        "git",
        &[
            "commit-tree",
            tree_sha.as_str(),
            "-p",
            target_sha.as_str(),
            "-p",
            feature_head_sha.as_str(),
        ],
        commit_out,
    )?;
    parse_fetched_sha(&commit_stdout, "integration merge commit")
}

/// Prepare a single `[X, F]` integration candidate commit for any target commit
/// `X` (`origin/<base>` or a preceding PR's queue commit `Q1`) using
/// `git merge-tree --write-tree --name-only -z` + `git commit-tree` without
/// mutating the working tree or rebasing `F`.
pub(crate) fn prepare_integration_candidate(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    req: &PrepareCandidateRequest,
) -> Result<PrepareCandidateOutcome, String> {
    if is_git_ancestor(runner, repo_root, &req.feature_head_sha, &req.target_sha)? {
        return Ok(PrepareCandidateOutcome::TargetAlreadyContainsFeature {
            target_sha: req.target_sha.clone(),
        });
    }
    if is_git_ancestor(runner, repo_root, &req.target_sha, &req.feature_head_sha)? {
        drop(verify_task_id_in_git_tree(
            runner,
            repo_root,
            req.feature_head_sha.as_str(),
            &req.task_id,
        )?);
        return Ok(PrepareCandidateOutcome::FeatureAlreadyContainsTarget {
            candidate_sha: req.feature_head_sha.clone(),
        });
    }

    let merge_tree = runner.run(
        "git",
        &[
            "--no-replace-objects",
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            req.target_sha.as_str(),
            req.feature_head_sha.as_str(),
        ],
        repo_root,
    )?;

    match merge_tree.status_code {
        Some(0) => {
            let tree_raw = merge_tree.stdout.split('\0').next().unwrap_or("");
            let tree_sha = parse_fetched_sha(tree_raw, "merge-tree result")?;
            let valid_tasks =
                verify_task_id_in_git_tree(runner, repo_root, tree_sha.as_str(), &req.task_id)?;
            let message = format!(
                "Merge {} onto {}\n\nTask: {}",
                req.head_branch,
                req.target_label,
                req.task_id.as_str(),
            );
            crate::commit_msg::validate_candidate_commit_message(
                req.feature_head_sha.as_str(),
                true,
                &message,
                &valid_tasks,
            )?;
            let candidate_sha = commit_integration_tree(
                runner,
                repo_root,
                &tree_sha,
                &req.target_sha,
                &req.feature_head_sha,
                &message,
            )?;
            Ok(PrepareCandidateOutcome::MergeCommitCreated { candidate_sha })
        }
        Some(1) => {
            let conflicting_files = parse_merge_tree_conflicts(&merge_tree.stdout)?;
            Ok(PrepareCandidateOutcome::Conflict { conflicting_files })
        }
        _ => Err(format!(
            "`git merge-tree` failed: {}",
            redact_urls_in_text(merge_tree.stderr.trim()),
        )),
    }
}

#[cfg(test)]
#[path = "../tests/unit/merge_pr/line_fixture.rs"]
mod line_fixture;

#[cfg(test)]
#[path = "../tests/unit/merge_pr/test_runner.rs"]
mod test_runner;

#[cfg(test)]
#[path = "../tests/unit/merge_pr.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/merge_pr.rs"]
mod proptests;
