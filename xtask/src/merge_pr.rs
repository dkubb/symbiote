//! Strict fast-forward GitHub pull request merger for `cargo xtask merge-pr`.
//!
//! Verifies all GitHub PR state, review, mergeability, status-check, branch-rule,
//! exact-SHA, and Git fast-forward ancestry invariants fail-closed before pushing
//! the exact PR head commit SHA onto the target base branch without rewriting
//! commits or triggering duplicate CI builds.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex_lite::Regex;
use serde::Deserialize;

use crate::domain::{
    AncestorCheckRunDecision, CheckRunOutcomeClass, CheckRunRole, FullGitSha, GateKind,
    GitBranchName, GitRemoteName, HeadCheckRunDecision, HeadCheckScope, PrMergeStateStatus,
    PrMergeableState, PrReviewDecision, PrState, PullRequestNumber, RepoSlug,
    classify_check_run_outcome, classify_check_run_role, decide_ancestor_check_run,
    decide_head_check_run,
};
use crate::runner::NullStdinCommand;

const DEFAULT_REMOTE: &str = "origin";

const PR_VIEW_JSON_FIELDS: &str = "number,url,state,isDraft,baseRefName,headRefName,headRefOid,mergeable,mergeStateStatus,reviewDecision,statusCheckRollup";

const USAGE_HINT: &str =
    "usage: cargo xtask merge-pr <PR> [--base <BRANCH>] [--remote <REMOTE>] [--dry-run]";

// Anchored exact Git `ls-remote` tab-separated record: `<oid>\t<refname>`.
// Rejects leading/trailing spaces, space separators, repeated tabs, blank
// lines, and control characters. `FullGitSha::try_new` validates the 40-hex SHA.
static LS_REMOTE_RECORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^([\x21-\x7e]{1,128})\t([\x21-\x7e]{1,512})$")
        .expect("LS_REMOTE_RECORD_RE must compile")
});

/// Parsed arguments for `cargo xtask merge-pr`.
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
}

pub(crate) struct SystemCommandRunner {
    gate: GateKind,
}

impl SystemCommandRunner {
    #[must_use]
    pub(crate) const fn new(gate: GateKind) -> Self {
        Self { gate }
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        self.run_with_timeout(program, args, cwd, self.gate.timeout().as_duration())
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        let output = NullStdinCommand::new(program, self.gate)
            .args(args)
            .current_dir(cwd)
            .env_remove("CARGO_TARGET_DIR")
            .run_output_with_timeout(&format!("failed to spawn `{program}`"), timeout)?;
        Ok(CommandOutput {
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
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
    pub(crate) base_ref_name: GitBranchName,
    pub(crate) head_ref_name: GitBranchName,
    pub(crate) head_ref_oid: FullGitSha,
    pub(crate) mergeable: PrMergeableState,
    pub(crate) merge_state_status: PrMergeStateStatus,
    pub(crate) review_decision: Option<PrReviewDecision>,
    pub(crate) status_checks: Vec<StatusCheck>,
}

/// Verified outcome of a `cargo xtask merge-pr` invocation.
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
    pub(crate) dry_run: bool,
    pub(crate) local_branch_fast_forwarded: bool,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    number: u32,
    url: String,
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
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
    check_runs: Vec<RawCommitCheckRun>,
}

#[derive(Debug, Deserialize)]
struct RawCommitCheckRun {
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCommitCombinedStatus {
    #[serde(default)]
    statuses: Vec<RawCommitStatus>,
}

#[derive(Debug, Deserialize)]
struct RawCommitStatus {
    context: String,
    state: String,
}

/// Entrypoint for `cargo xtask merge-pr <PR> [--base <BRANCH>] [--remote <REMOTE>] [--dry-run]`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut runner = SystemCommandRunner::new(GateKind::NetworkHelper);
    run_and_print(repo_root, extra_args, &mut runner)
}

pub(crate) fn run_and_print(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    let outcome = run_with_runner(repo_root, extra_args, runner)?;
    print!("{}", format_outcome(&outcome));
    Ok(())
}

/// Parse CLI arguments for `cargo xtask merge-pr`.
pub(crate) fn parse_args(extra_args: &[String]) -> Result<MergePrArgs, String> {
    let mut pr_number: Option<PullRequestNumber> = None;
    let mut expected_base: Option<GitBranchName> = None;
    let mut raw_remote: Option<&str> = None;
    let mut dry_run = false;

    let mut idx = 0usize;
    while idx < extra_args.len() {
        let arg = extra_args[idx].as_str();
        if arg == "--dry-run" {
            dry_run = true;
            idx += 1;
        } else if arg == "--base" {
            let value = extra_args
                .get(idx + 1)
                .ok_or_else(|| format!("`--base` requires a branch name ({USAGE_HINT})"))?;
            set_expected_base(&mut expected_base, value)?;
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--base=") {
            set_expected_base(&mut expected_base, value)?;
            idx += 1;
        } else if arg == "--remote" {
            let value = extra_args
                .get(idx + 1)
                .ok_or_else(|| format!("`--remote` requires a remote name ({USAGE_HINT})"))?;
            set_raw_remote(&mut raw_remote, value)?;
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--remote=") {
            set_raw_remote(&mut raw_remote, value)?;
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown `merge-pr` option `{arg}` ({USAGE_HINT})"));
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
            idx += 1;
        }
    }

    let pr_number =
        pr_number.ok_or_else(|| format!("missing required `<PR>` number ({USAGE_HINT})"))?;
    let remote_name = raw_remote.unwrap_or(DEFAULT_REMOTE);
    let remote = GitRemoteName::try_new(remote_name.to_owned())
        .map_err(|err| format!("invalid `--remote` name `{remote_name}`: {err}"))?;

    Ok(MergePrArgs { pr_number, expected_base, remote, dry_run })
}

fn set_expected_base(slot: &mut Option<GitBranchName>, raw: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--base` option ({USAGE_HINT})"));
    }
    let branch = GitBranchName::try_new(raw.to_owned())
        .map_err(|err| format!("invalid `--base` branch `{raw}`: {err}"))?;
    *slot = Some(branch);
    Ok(())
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
        base_ref_name,
        head_ref_name,
        head_ref_oid,
        mergeable,
        merge_state_status,
        review_decision,
        status_checks,
    })
}

/// Parse required status check context names from GitHub's
/// `GET /repos/{owner}/{repo}/rules/branches/{branch}` response JSON.
pub(crate) fn parse_required_checks_from_branch_rules(
    raw_json: &str,
) -> Result<BTreeSet<String>, String> {
    let rules: Vec<RawBranchRule> = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse GitHub branch rules JSON: {err}"))?;
    let mut required = BTreeSet::new();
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
    Ok(required)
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

fn evaluate_pr_status_checks(
    pr: PullRequestNumber,
    status_checks: &[StatusCheck],
    required_checks: &BTreeSet<String>,
) -> Result<(usize, BTreeSet<String>, BTreeSet<String>), String> {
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
                                "PR #{pr} check `{name}` is `{status}` (expected `COMPLETED`/`SUCCESS`)"
                            ));
                        }
                        return Err(format!(
                            "PR #{pr} check `{name}` concluded with `{conclusion}` (expected `SUCCESS`)"
                        ));
                    }
                }
            }
            StatusCheck::StatusContext { context, state } => {
                if state != "SUCCESS" {
                    return Err(format!(
                        "PR #{pr} status context `{context}` is `{state}` (expected `SUCCESS`)"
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
        evaluate_pr_status_checks(pr, &snapshot.status_checks, required_checks)?;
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

/// Execute `merge-pr` with an injected [`CommandRunner`].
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

    let repo_nwo = parse_repo_nwo(&run_checked(
        runner,
        "gh",
        &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        repo_root,
    )?)?;
    let rules_endpoint = format!(
        "repos/{repo_nwo}/rules/branches/{}",
        encode_branch_path_segment(&snapshot.base_ref_name)
    );
    let rules_json = run_checked(runner, "gh", &["api", &rules_endpoint], repo_root)?;
    let required_checks = parse_required_checks_from_branch_rules(&rules_json)?;

    let (passed_checks, head_passing_checks) = evaluate_pr_readiness_with_passing(
        &snapshot,
        args.expected_base.as_ref(),
        &required_checks,
    )?;

    let (old_base_sha, fetched_head_sha) =
        fetch_and_verify_fast_forward_shas(runner, repo_root, &args, &snapshot)?;

    verify_ancestor_builds_passing(
        runner,
        repo_root,
        &repo_nwo,
        &old_base_sha,
        &fetched_head_sha,
        &head_passing_checks,
    )?;

    let local_branch_fast_forwarded = if args.dry_run {
        false
    } else {
        let verified_refs = pre_push_gate::verify_remote_refs_before_push(
            runner,
            repo_root,
            &args.remote,
            &snapshot.base_ref_name,
            args.pr_number,
            &old_base_sha,
            &fetched_head_sha,
        )?;
        verified_refs.push(runner)?;
        sync_local_checkout_if_on_clean_base(
            runner,
            repo_root,
            &args.remote,
            &snapshot.base_ref_name,
            &fetched_head_sha,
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
        dry_run: args.dry_run,
        local_branch_fast_forwarded,
    })
}

fn fetch_and_verify_fast_forward_shas(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    args: &MergePrArgs,
    snapshot: &PullRequestSnapshot,
) -> Result<(FullGitSha, FullGitSha), String> {
    let base_refspec = format!("refs/heads/{}", snapshot.base_ref_name);
    drop(run_checked(
        runner,
        "git",
        &["fetch", "--no-tags", args.remote.as_str(), &base_refspec],
        repo_root,
    )?);
    let old_base_sha = parse_fetched_sha(
        &run_checked(runner, "git", &["rev-parse", "FETCH_HEAD"], repo_root)?,
        &format!("{}/{}", args.remote, snapshot.base_ref_name),
    )?;

    let pr_refspec = format!("refs/pull/{}/head", args.pr_number);
    drop(run_checked(
        runner,
        "git",
        &["fetch", "--no-tags", args.remote.as_str(), &pr_refspec],
        repo_root,
    )?);
    let fetched_head_sha = parse_fetched_sha(
        &run_checked(runner, "git", &["rev-parse", "FETCH_HEAD"], repo_root)?,
        &pr_refspec,
    )?;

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
    verify_minimal_dag_merge_topology(
        runner,
        repo_root,
        &base_label,
        &old_base_sha,
        &fetched_head_sha,
    )?;

    Ok((old_base_sha, fetched_head_sha))
}

/// Render a human-readable summary of a completed or dry-run `merge-pr` execution.
#[must_use]
pub(crate) fn format_outcome(outcome: &MergePrOutcome) -> String {
    let old_short = &outcome.old_base_sha.as_str()[..9];
    let new_short = &outcome.new_head_sha.as_str()[..9];
    let push_cmd = format!(
        "git push {} {}:refs/heads/{}",
        outcome.remote, outcome.new_head_sha, outcome.base_branch
    );
    if outcome.dry_run {
        format!(
            "merge-pr (dry-run): PR #{} ({}) verified for strict fast-forward\n  base: {}/{} ({old_short} -> {new_short})\n  head: {} ({})\n  checks: {} passed ({} required by branch rules)\n  push: {push_cmd}\n",
            outcome.pr_number,
            outcome.pr_url,
            outcome.remote,
            outcome.base_branch,
            outcome.head_branch,
            outcome.new_head_sha,
            outcome.passed_checks,
            outcome.required_checks,
        )
    } else {
        let local_note = if outcome.local_branch_fast_forwarded {
            format!("fast-forwarded local `{}` to `{new_short}`", outcome.base_branch)
        } else {
            "left local checkout unchanged (not on a clean target base branch)".to_owned()
        };
        format!(
            "merge-pr: fast-forwarded PR #{} ({}) onto {}/{} ({old_short} -> {new_short})\n  head: {} ({})\n  checks: {} passed ({} required by branch rules)\n  local: {local_note}\n",
            outcome.pr_number,
            outcome.pr_url,
            outcome.remote,
            outcome.base_branch,
            outcome.head_branch,
            outcome.new_head_sha,
            outcome.passed_checks,
            outcome.required_checks,
        )
    }
}

fn check_command_output(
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
        return Err(format!("`{program} {}` failed: {detail}", args.join(" ")));
    }
    Ok(output.stdout)
}

pub(crate) fn run_checked(
    runner: &mut impl CommandRunner,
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

pub(crate) fn parse_repo_nwo(raw: &str) -> Result<String, String> {
    RepoSlug::try_new(raw.to_owned())
        .map(RepoSlug::into_inner)
        .map_err(|err| format!("invalid repository slug `{}`: {err}", raw.trim()))
}

pub(crate) fn parse_fetched_sha(raw: &str, label: &str) -> Result<FullGitSha, String> {
    FullGitSha::try_new(raw.trim().to_ascii_lowercase()).map_err(|err| {
        format!("invalid commit SHA resolved for `{label}` (`{}`): {err}", raw.trim())
    })
}

fn is_git_ancestor(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    ancestor: &FullGitSha,
    descendant: &FullGitSha,
) -> Result<bool, String> {
    let output = runner.run(
        "git",
        &["merge-base", "--is-ancestor", ancestor.as_str(), descendant.as_str()],
        repo_root,
    )?;
    match output.status_code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("`git merge-base --is-ancestor` failed: {}", output.stderr.trim())),
    }
}

fn verify_fast_forward_ancestry(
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
pub(crate) fn parse_merge_parents_lines(
    raw: &str,
) -> Result<Vec<(FullGitSha, Vec<FullGitSha>)>, String> {
    let mut merges = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(commit_raw) = parts.next() else {
            continue;
        };
        let commit = parse_fetched_sha(commit_raw, "merge commit")?;
        let mut parents = Vec::new();
        for parent_raw in parts {
            parents.push(parse_fetched_sha(parent_raw, "merge parent")?);
        }
        if parents.len() < 2 {
            return Err(format!(
                "invalid `git rev-list --merges --parents` line `{}`: expected at least 2 parents",
                line.trim()
            ));
        }
        merges.push((commit, parents));
    }
    Ok(merges)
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

/// Parsed remote base branch and pull request head SHAs from `git ls-remote`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedPrePushRefs {
    pub(crate) base_sha: Option<FullGitSha>,
    pub(crate) pr_head_sha: Option<FullGitSha>,
}

/// Parse exact `<40-hex-sha>\t<refname>` entries from
/// `git ls-remote <remote> <base_ref> <pr_head_ref>`.
///
/// Matches `base_ref` and `pr_head_ref` by exact full ref name in any order,
/// accepts `\n` or `\r\n` line endings, and fails closed on blank lines,
/// space-separated or whitespace-padded lines, repeated tabs, invalid SHAs,
/// duplicate entries, or unexpected refs.
pub(crate) fn parse_pre_push_ls_remote(
    raw: &str,
    base_ref: &str,
    pr_head_ref: &str,
) -> Result<ObservedPrePushRefs, String> {
    let mut base_sha: Option<FullGitSha> = None;
    let mut pr_head_sha: Option<FullGitSha> = None;

    for line in raw.lines() {
        let Some(caps) = LS_REMOTE_RECORD_RE.captures(line) else {
            return Err(format!(
                "`git ls-remote` returned malformed line `{line}`: expected `<40-hex-sha>\\t<refname>`"
            ));
        };
        let sha_raw = &caps[1];
        let ref_name = &caps[2];
        let sha = FullGitSha::try_new(sha_raw.to_ascii_lowercase()).map_err(|err| {
            format!("invalid commit SHA resolved for `{ref_name}` (`{sha_raw}`): {err}")
        })?;

        if ref_name == base_ref {
            if base_sha.is_some() {
                return Err(format!("`git ls-remote` returned duplicate ref `{base_ref}`"));
            }
            base_sha = Some(sha);
        } else if ref_name == pr_head_ref {
            if pr_head_sha.is_some() {
                return Err(format!("`git ls-remote` returned duplicate ref `{pr_head_ref}`"));
            }
            pr_head_sha = Some(sha);
        } else {
            return Err(format!("`git ls-remote` returned unexpected ref `{ref_name}`"));
        }
    }

    Ok(ObservedPrePushRefs { base_sha, pr_head_sha })
}

/// Validate recorded GitHub check runs and status contexts on an ancestor
/// commit (commits with no recorded checks are permitted).
///
/// When `superseded_by_passing_checks` is `Some(descendant_passing)`, a
/// `completed`/`cancelled` check run is accepted only if a strictly later
/// descendant commit containing `commit` passed all required checks including
/// that check name. Real failures (`failure`, `timed_out`, etc.), still-running
/// checks (`in_progress`, `queued`, etc.), and non-superseded cancelled checks
/// (such as on `origin/<base>`) always fail closed.
pub(crate) fn validate_ancestor_commit_checks(
    commit: &FullGitSha,
    check_runs_json: &str,
    status_json: &str,
    superseded_by_passing_checks: Option<&BTreeSet<String>>,
) -> Result<usize, String> {
    let runs: RawCommitCheckRuns = serde_json::from_str(check_runs_json).map_err(|err| {
        format!("failed to parse GitHub check-runs JSON for ancestor `{commit}`: {err}")
    })?;
    let combined: RawCommitCombinedStatus = serde_json::from_str(status_json).map_err(|err| {
        format!("failed to parse GitHub combined status JSON for ancestor `{commit}`: {err}")
    })?;

    let mut passing_on_ancestor = BTreeSet::new();
    for run in &runs.check_runs {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        if classify_check_run_outcome(status, conclusion) == CheckRunOutcomeClass::CompletedSuccess
        {
            passing_on_ancestor.insert(name);
        }
    }

    for run in &runs.check_runs {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        let outcome = classify_check_run_outcome(status, conclusion);
        let role = classify_check_run_role(name);
        let has_same_name_passing_run = passing_on_ancestor.contains(name);
        let superseded = superseded_by_passing_checks.is_some_and(|passing| passing.contains(name));
        if decide_ancestor_check_run(outcome, role, has_same_name_passing_run, superseded)
            == AncestorCheckRunDecision::Reject
        {
            return Err(format!(
                "ancestor commit `{commit}` check run `{name}` is `{status}`/`{conclusion}` (all ancestor builds must pass before merging; cancelled runs are accepted only when superseded by a later passing commit containing the ancestor)"
            ));
        }
    }

    for status in &combined.statuses {
        let context = status.context.trim();
        let state = status.state.trim();
        if !state.eq_ignore_ascii_case("success") {
            return Err(format!(
                "ancestor commit `{commit}` status `{context}` is `{state}` (all ancestor builds must pass before merging)"
            ));
        }
    }

    Ok(runs.check_runs.len() + combined.statuses.len())
}

fn verify_minimal_dag_merge_topology(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    base_label: &str,
    old_base_sha: &FullGitSha,
    fetched_head_sha: &FullGitSha,
) -> Result<(), String> {
    let range = format!("{old_base_sha}..{fetched_head_sha}");
    let out =
        run_checked(runner, "git", &["rev-list", "--merges", "--parents", &range], repo_root)?;
    let merges = parse_merge_parents_lines(&out)?;

    for (commit, parents) in &merges {
        for (i, parent_a) in parents.iter().enumerate() {
            for (j, parent_b) in parents.iter().enumerate() {
                if i != j && is_git_ancestor(runner, repo_root, parent_a, parent_b)? {
                    return Err(format!(
                        "redundant merge commit `{commit}`: parent `{parent_a}` is already an ancestor of parent `{parent_b}`"
                    ));
                }
            }
        }
        if *commit == *fetched_head_sha && parents[0] != *old_base_sha {
            return Err(format!(
                "merge commit HEAD `{fetched_head_sha}` has first parent `{}`, expected `{base_label}` (`{old_base_sha}`); avoid foxtrot merges or reset to `{base_label}` and re-merge",
                parents[0],
            ));
        }
    }
    Ok(())
}

fn verify_ancestor_builds_passing(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    old_base_sha: &FullGitSha,
    fetched_head_sha: &FullGitSha,
    head_passing_checks: &BTreeSet<String>,
) -> Result<(), String> {
    let range = format!("{old_base_sha}..{fetched_head_sha}");
    let rev_list_out = run_checked(runner, "git", &["rev-list", &range], repo_root)?;
    let range_commits = parse_commit_sha_lines(&rev_list_out)?;

    let mut ancestors: Vec<(FullGitSha, Option<&BTreeSet<String>>)> =
        Vec::with_capacity(range_commits.len() + 1);
    ancestors.push((old_base_sha.clone(), None));
    for sha in range_commits {
        if sha != *fetched_head_sha {
            ancestors.push((sha, Some(head_passing_checks)));
        }
    }

    for (ancestor, superseded) in &ancestors {
        let check_runs_endpoint = format!("repos/{repo_nwo}/commits/{ancestor}/check-runs");
        let check_runs_json = run_checked(runner, "gh", &["api", &check_runs_endpoint], repo_root)?;
        let status_endpoint = format!("repos/{repo_nwo}/commits/{ancestor}/status");
        let status_json = run_checked(runner, "gh", &["api", &status_endpoint], repo_root)?;
        let _ =
            validate_ancestor_commit_checks(ancestor, &check_runs_json, &status_json, *superseded)?;
    }
    Ok(())
}

mod pre_push_gate {
    use std::path::Path;

    use crate::domain::{
        FullGitSha, GitBranchName, GitRemoteName, PrePushDecision, PrePushRefStatus,
        PullRequestNumber, decide_pre_push,
    };

    use super::{CommandRunner, ObservedPrePushRefs, parse_pre_push_ls_remote, run_checked};

    /// Sealed single-use witness proving both the remote base ref and the remote
    /// PR head ref matched their verified commit SHAs in one `git ls-remote`
    /// check right before you push.
    pub(super) struct VerifiedPrePushRefs<'a> {
        repo_root: &'a Path,
        remote: &'a GitRemoteName,
        push_refspec: String,
    }

    fn authorize_pre_push_refs<'a>(
        repo_root: &'a Path,
        remote: &'a GitRemoteName,
        base_branch: &GitBranchName,
        pr_number: PullRequestNumber,
        expected_base_sha: &FullGitSha,
        expected_head_sha: &FullGitSha,
        observed: &ObservedPrePushRefs,
    ) -> Result<VerifiedPrePushRefs<'a>, String> {
        let mut current_base = expected_base_sha;
        let base_status = match &observed.base_sha {
            None => PrePushRefStatus::Missing,
            Some(actual) if actual == expected_base_sha => PrePushRefStatus::Matched,
            Some(actual) => {
                current_base = actual;
                PrePushRefStatus::Changed
            }
        };

        let mut current_head = expected_head_sha;
        let pr_head_status = match &observed.pr_head_sha {
            None => PrePushRefStatus::Missing,
            Some(actual) if actual == expected_head_sha => PrePushRefStatus::Matched,
            Some(actual) => {
                current_head = actual;
                PrePushRefStatus::Changed
            }
        };

        let base_label = format!("{remote}/{base_branch}");
        let base_ref = format!("refs/heads/{base_branch}");
        let pr_head_ref = format!("refs/pull/{pr_number}/head");

        match decide_pre_push(base_status, pr_head_status) {
            PrePushDecision::AllowPush => Ok(VerifiedPrePushRefs {
                repo_root,
                remote,
                push_refspec: format!("{expected_head_sha}:{base_ref}"),
            }),
            PrePushDecision::BaseMissing => Err(format!(
                "`git ls-remote` returned no ref for PR #{pr_number} base `{base_label}` (`{base_ref}`)"
            )),
            PrePushDecision::BaseChanged => Err(format!(
                "PR #{pr_number} base `{base_label}` moved from `{expected_base_sha}` to `{current_base}` during verification. Reset or re-merge onto `{current_base}` and run CI again before you push."
            )),
            PrePushDecision::PrHeadMissing => Err(format!(
                "`git ls-remote` returned no ref for PR #{pr_number} head (`{pr_head_ref}`)"
            )),
            PrePushDecision::PrHeadChanged => Err(format!(
                "PR #{pr_number} has a new head `{current_head}` (expected `{expected_head_sha}` at `{pr_head_ref}`). When its checks pass, run `cargo xtask merge-pr {pr_number} --base {base_branch} --remote {remote}` again."
            )),
        }
    }

    pub(super) fn verify_remote_refs_before_push<'a>(
        runner: &mut impl CommandRunner,
        repo_root: &'a Path,
        remote: &'a GitRemoteName,
        base_branch: &GitBranchName,
        pr_number: PullRequestNumber,
        expected_base_sha: &FullGitSha,
        expected_head_sha: &FullGitSha,
    ) -> Result<VerifiedPrePushRefs<'a>, String> {
        let base_ref = format!("refs/heads/{base_branch}");
        let pr_head_ref = format!("refs/pull/{pr_number}/head");
        let out = run_checked(
            runner,
            "git",
            &["ls-remote", remote.as_str(), &base_ref, &pr_head_ref],
            repo_root,
        )?;
        let observed = parse_pre_push_ls_remote(&out, &base_ref, &pr_head_ref)?;
        authorize_pre_push_refs(
            repo_root,
            remote,
            base_branch,
            pr_number,
            expected_base_sha,
            expected_head_sha,
            &observed,
        )
    }

    impl VerifiedPrePushRefs<'_> {
        pub(super) fn push(self, runner: &mut impl CommandRunner) -> Result<(), String> {
            let Self { repo_root, remote, push_refspec } = self;
            drop(run_checked(runner, "git", &["push", remote.as_str(), &push_refspec], repo_root)?);
            Ok(())
        }
    }
}

fn sync_local_checkout_if_on_clean_base(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    base_branch: &GitBranchName,
    new_head_sha: &FullGitSha,
) -> Result<bool, String> {
    drop(run_checked(runner, "git", &["fetch", "--prune", remote.as_str()], repo_root)?);
    let branch_out =
        runner.run("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], repo_root)?;
    if !branch_out.success() || branch_out.stdout.trim() != base_branch.as_str() {
        return Ok(false);
    }
    let status_out = run_checked(runner, "git", &["status", "--porcelain"], repo_root)?;
    if !status_out.trim().is_empty() {
        return Ok(false);
    }
    drop(run_checked(runner, "git", &["merge", "--ff-only", new_head_sha.as_str()], repo_root)?);
    Ok(true)
}

#[cfg(test)]
#[path = "../tests/unit/merge_pr.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/merge_pr.rs"]
mod proptests;
