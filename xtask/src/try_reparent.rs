//! Speculative branch reparenting verifier for `cargo xtask try-reparent`.
//!
//! Tests whether a child/grandchild branch actually depends on its parent
//! branch or can collapse directly onto a grandparent branch (such as `main`)
//! inside an isolated detached worktree using a 3-stage cheap-to-expensive
//! verification funnel:
//! 1. Stage 1: pure Git clean-apply replay of `<parent>..<branch>` onto the
//!    target (`<remote>/<grandparent>` HEAD first, falling back to
//!    `git merge-base <parent> <grandparent>` on textual conflict, with optional
//!    `--bisect-parent-prefix` binary search over unmerged parent commits).
//! 2. Stage 2: fast local `cargo xtask check && cargo xtask test`, plus
//!    optional hosted Linux what-if CI on `dkubb/try/reparent-<slug>`.
//! 3. Stage 3 (`--collapse` only): per-commit diff-scoped `cargo xtask rti`
//!    across `<target>..<reparented_head>`, followed by compare-and-swap branch
//!    promotion, optional `dag-chart dependency remove`, and temp-ref cleanup.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::{
    AttemptInclusion, AttemptProgress, BisectProbeOutcome, BisectWindow, CheckRunOutcomeClass,
    CheckRunRole, CollapseAction, CollapseFailureKind, FullGitSha, GateExit, GateKind,
    GitBranchName, GitRemoteName, HeadCheckRunDecision, HeadCheckScope, ParentTipChoice,
    ParentTipRelation, ProbeDisposition, PushAction, ReparentTargetKind, ReplayExit, TaskId,
    WhatIfCiState, WhatIfVerdictKind, classify_check_evidence, classify_check_run_outcome,
    classify_check_run_role, classify_gate_exit, classify_replay_exit, classify_suite_attempt,
    decide_collapse_action, decide_head_check_run, decide_probe_disposition,
    decide_push_what_if_action, next_deterministic_committer_timestamp, resolve_parent_tip,
    summarize_attempt_verdict,
};
use crate::merge_pr::{
    CommandOutput, CommandRunner, SystemCommandRunner, VERIFIED_REMOTE_SLOT,
    parse_commit_sha_lines, parse_fetched_sha, parse_paginated_json_pages, parse_repo_nwo,
    read_required_checks, run_checked, run_checked_with_env, run_checked_with_verified_remote,
    run_with_verified_remote, verify_remote_matches_gh_repo,
};

const DEFAULT_REMOTE: &str = "origin";
const DEFAULT_DAG_CHART_BIN: &str = "dag-chart";
const TEMP_REF_PREFIX: &str = "dkubb/try/reparent-";
const MAX_WHAT_IF_REF_BYTES: usize = 256;
const WHAT_IF_HASH_SUFFIX_BYTES: usize = 17;
const MAX_WHAT_IF_SLUG_BYTES: usize =
    MAX_WHAT_IF_REF_BYTES - TEMP_REF_PREFIX.len() - WHAT_IF_HASH_SUFFIX_BYTES;
const SOURCE_COMMIT_LOG_FORMAT: &str = "--format=%H%x1f%cn%x1f%ce%x1f%ct";

pub(crate) const CLI_USAGE_SPEC: &str = "try-reparent <BRANCH> --onto <GRANDPARENT> [--parent <PARENT>] [--remote <REMOTE>] [--task <TASK_ID> --dep <DEP_ID>] [--push-what-if] [--collapse] [--bisect-parent-prefix]";

static WORKTREE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Validated distinct `plan.yaml` dependency edge `(task_id -> dep_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskEdge {
    task_id: TaskId,
    dep_id: TaskId,
}

impl TaskEdge {
    fn try_new(task_id: TaskId, dep_id: TaskId) -> Result<Self, String> {
        if task_id.as_str().starts_with('-') {
            return Err(format!("`--task` ID `{task_id}` must not start with `-`"));
        }
        if dep_id.as_str().starts_with('-') {
            return Err(format!("`--dep` ID `{dep_id}` must not start with `-`"));
        }
        if task_id == dep_id {
            return Err(format!("`--task` and `--dep` must differ (both are `{task_id}`)"));
        }
        Ok(Self { task_id, dep_id })
    }

    pub(crate) const fn task_id(&self) -> &TaskId {
        &self.task_id
    }

    pub(crate) const fn dep_id(&self) -> &TaskId {
        &self.dep_id
    }

    pub(crate) fn dependency_remove_args(&self) -> [&str; 7] {
        [
            "--file",
            "plan.yaml",
            "dependency",
            "remove",
            "--",
            self.task_id.as_str(),
            self.dep_id.as_str(),
        ]
    }
}

/// Collision-resistant bounded remote probe ref `dkubb/try/reparent-<slug>-<16-hex-hash>`.
///
/// Bounding the sanitized slug to [`MAX_WHAT_IF_SLUG_BYTES`] before appending the hash
/// guarantees every valid [`GitBranchName`] (up to 256 bytes) produces a valid ref <= 256 bytes,
/// and typing the ref prevents user branches from being passed to probe push or delete helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WhatIfRef(String);

impl WhatIfRef {
    #[must_use]
    pub(crate) fn for_branch(branch: &GitBranchName) -> Self {
        let mut slug = String::new();
        for byte in branch.as_str().bytes() {
            if byte.is_ascii_alphanumeric() {
                slug.push(char::from(byte.to_ascii_lowercase()));
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
        }
        slug.truncate(MAX_WHAT_IF_SLUG_BYTES);
        while slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push_str("branch");
        }
        let hash = fnv1a_64(branch.as_str().as_bytes());
        Self(format!("{TEMP_REF_PREFIX}{slug}-{hash:016x}"))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn full_ref(&self) -> String {
        format!("refs/heads/{}", self.0)
    }

    pub(crate) fn push_refspec(&self, sha: &FullGitSha) -> String {
        format!("{sha}:{}", self.full_ref())
    }

    pub(crate) fn delete_refspec(&self) -> String {
        format!(":{}", self.full_ref())
    }

    pub(crate) fn lease_arg(&self, expected_sha: &FullGitSha) -> String {
        format!("--force-with-lease={}:{expected_sha}", self.full_ref())
    }
}

impl std::fmt::Display for WhatIfRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Closed execution mode for `cargo xtask try-reparent`.
///
/// Eliminates invalid flag combinations such as `--task`/`--dep` without `--collapse`
/// or `--collapse` without hosted what-if CI verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TryReparentMode {
    Local,
    PushWhatIf,
    Collapse { task_edge: Option<TaskEdge> },
}

/// Parsed CLI arguments for `cargo xtask try-reparent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TryReparentArgs {
    pub(crate) branch: GitBranchName,
    pub(crate) grandparent: GitBranchName,
    pub(crate) parent: Option<GitBranchName>,
    pub(crate) remote: GitRemoteName,
    pub(crate) mode: TryReparentMode,
    pub(crate) bisect_parent_prefix: bool,
}

/// Closed stage-specific outcome eliminating impossible flat field combinations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutcomeStage {
    Local {
        target_kind: ReparentTargetKind,
        target_sha: FullGitSha,
    },
    WhatIf {
        target_kind: ReparentTargetKind,
        target_sha: FullGitSha,
        what_if_ref: WhatIfRef,
        what_if_ci: WhatIfCiState,
    },
    Collapsed {
        plan: CollapsePlan,
        what_if_ref: WhatIfRef,
        rti_commits_verified: usize,
        cleanup_warning: Option<String>,
    },
}

/// Verified outcome of a `cargo xtask try-reparent` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TryReparentOutcome {
    pub(crate) branch: GitBranchName,
    pub(crate) parent: GitBranchName,
    pub(crate) grandparent: GitBranchName,
    pub(crate) remote: GitRemoteName,
    pub(crate) reparented_head: FullGitSha,
    pub(crate) commit_count: usize,
    pub(crate) stage: OutcomeStage,
}

#[derive(Debug, Deserialize)]
struct RawCommitCheckRunsPage {
    #[serde(default)]
    total_count: Option<usize>,
    #[serde(default)]
    check_runs: Vec<RawCommitCheckRun>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct RawCheckSuiteRef {
    id: u64,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct RawCommitCheckRun {
    #[serde(default)]
    id: Option<u64>,
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    check_suite: Option<RawCheckSuiteRef>,
}

#[derive(Debug, Deserialize)]
struct RawWhatIfWorkflowRunsPage {
    #[serde(default)]
    total_count: Option<usize>,
    #[serde(default)]
    workflow_runs: Vec<RawWhatIfWorkflowRun>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct RawWhatIfWorkflowRun {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    run_number: Option<u64>,
    #[serde(default)]
    run_attempt: Option<u64>,
    #[serde(default)]
    event: String,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    check_suite_id: Option<u64>,
}

/// Completeness-verified paginated GitHub check runs for one candidate commit.
///
/// Requires a nonzero `id` on every record, rejects conflicting duplicate IDs across
/// pages, rejects missing `total_count` or fewer distinct IDs than `total_count`, and
/// stores only the deduplicated validated collection.
#[derive(Debug)]
pub(crate) struct CompleteCheckRuns {
    check_runs: Vec<RawCommitCheckRun>,
}

impl CompleteCheckRuns {
    pub(crate) fn parse(raw_json: &str, commit: &FullGitSha) -> Result<Self, String> {
        let pages: Vec<RawCommitCheckRunsPage> = parse_paginated_json_pages(
            raw_json,
            &format!("GitHub check-runs JSON for `{commit}`"),
        )?;
        if pages.iter().any(|page| page.total_count.is_none()) {
            return Err(format!(
                "paginated GitHub check-runs response for `{commit}` omitted `total_count`"
            ));
        }
        let expected_total = pages.iter().filter_map(|page| page.total_count).max().unwrap_or(0);
        let mut by_id: BTreeMap<NonZeroU64, RawCommitCheckRun> = BTreeMap::new();
        for run in pages.into_iter().flat_map(|page| page.check_runs) {
            let Some(id) = run.id.and_then(NonZeroU64::new) else {
                return Err(format!(
                    "paginated GitHub check-runs response for `{commit}` contains a check run missing a valid nonzero `id`"
                ));
            };
            if let Some(prev) = by_id.get(&id) {
                if prev != &run {
                    return Err(format!(
                        "paginated GitHub check-runs response for `{commit}` contains conflicting duplicate check run `{id}`"
                    ));
                }
            } else {
                by_id.insert(id, run);
            }
        }
        if by_id.len() < expected_total {
            return Err(format!(
                "paginated GitHub check-runs response for `{commit}` is incomplete: observed {} distinct check-run IDs, expected at least {expected_total}",
                by_id.len(),
            ));
        }
        Ok(Self { check_runs: by_id.into_values().collect() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VerifiedProgress {
    InProgress,
    Succeeded,
    Failed { detail: String },
}

impl VerifiedProgress {
    const fn as_attempt_progress(&self) -> AttemptProgress {
        match self {
            Self::InProgress => AttemptProgress::InProgress,
            Self::Succeeded => AttemptProgress::CompletedSuccess,
            Self::Failed { .. } => AttemptProgress::CompletedFailed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DispatchAttemptState {
    Absent,
    Verified {
        latest_suite_id: NonZeroU64,
        progress: VerifiedProgress,
        superseded_suite_ids: BTreeSet<NonZeroU64>,
    },
}

/// Attempt-scoped summary of verified `workflow_dispatch` `ci.yml` runs for one candidate SHA.
///
/// Private closed state ensures every verified attempt carries a nonzero `check_suite_id`,
/// typed [`VerifiedProgress`] (excluding `NoDispatch`), and its superseded dispatch suite IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LatestDispatchAttempt {
    state: DispatchAttemptState,
}

struct ParsedDispatchRun {
    order_key: (NonZeroU64, NonZeroU64),
    suite_id: NonZeroU64,
    outcome: Option<Result<(), String>>,
}

fn parse_workflow_run_pages(
    raw_json: &str,
    expected_head: &FullGitSha,
) -> Result<BTreeMap<NonZeroU64, RawWhatIfWorkflowRun>, String> {
    let pages: Vec<RawWhatIfWorkflowRunsPage> = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse GitHub workflow_dispatch runs JSON: {err}"))?;
    if pages.is_empty() {
        return Err("GitHub workflow_dispatch runs JSON returned zero pages".to_owned());
    }
    if pages.iter().any(|page| page.total_count.is_none()) {
        return Err(format!(
            "paginated GitHub workflow_dispatch runs response for `{expected_head}` omitted `total_count`"
        ));
    }
    let expected_total = pages.iter().filter_map(|page| page.total_count).max().unwrap_or(0);
    let mut by_id: BTreeMap<NonZeroU64, RawWhatIfWorkflowRun> = BTreeMap::new();
    for run in pages.into_iter().flat_map(|page| page.workflow_runs) {
        let Some(id) = run.id.and_then(NonZeroU64::new) else {
            return Err(format!(
                "paginated GitHub workflow_dispatch runs response for `{expected_head}` contains a workflow run missing a valid nonzero `id`"
            ));
        };
        if let Some(prev) = by_id.get(&id) {
            if prev != &run {
                return Err(format!(
                    "paginated GitHub workflow_dispatch runs response for `{expected_head}` contains conflicting duplicate workflow run `{id}`"
                ));
            }
        } else {
            by_id.insert(id, run);
        }
    }
    if by_id.len() < expected_total {
        return Err(format!(
            "paginated GitHub workflow_dispatch runs response for `{expected_head}` is incomplete: observed {} distinct workflow-run IDs, expected at least {expected_total}",
            by_id.len(),
        ));
    }
    Ok(by_id)
}

fn collect_matching_dispatch_runs(
    by_id: BTreeMap<NonZeroU64, RawWhatIfWorkflowRun>,
    expected_head: &FullGitSha,
) -> Result<(BTreeSet<NonZeroU64>, Vec<ParsedDispatchRun>), String> {
    let mut dispatch_suite_ids = BTreeSet::new();
    let mut matching_runs = Vec::new();
    for run in by_id.into_values() {
        if run.event.trim().eq_ignore_ascii_case("workflow_dispatch")
            && run.head_sha.trim().eq_ignore_ascii_case(expected_head.as_str())
        {
            let Some(suite_id) = run.check_suite_id.and_then(NonZeroU64::new) else {
                return Err(format!(
                    "GitHub workflow_dispatch run for `{expected_head}` is missing a valid nonzero `check_suite_id`"
                ));
            };
            let Some(run_number) = run.run_number.and_then(NonZeroU64::new) else {
                return Err(format!(
                    "GitHub workflow_dispatch run for `{expected_head}` is missing a valid nonzero `run_number`"
                ));
            };
            let Some(run_attempt) = run.run_attempt.and_then(NonZeroU64::new) else {
                return Err(format!(
                    "GitHub workflow_dispatch run for `{expected_head}` is missing a valid nonzero `run_attempt`"
                ));
            };
            let outcome = if run.status.trim().eq_ignore_ascii_case("completed") {
                let conc = run.conclusion.as_deref().map_or("", str::trim);
                if conc.eq_ignore_ascii_case("success") {
                    Some(Ok(()))
                } else {
                    let label = if conc.is_empty() { "missing conclusion" } else { conc };
                    Some(Err(label.to_owned()))
                }
            } else {
                None
            };
            dispatch_suite_ids.insert(suite_id);
            matching_runs.push(ParsedDispatchRun {
                order_key: (run_number, run_attempt),
                suite_id,
                outcome,
            });
        }
    }
    Ok((dispatch_suite_ids, matching_runs))
}

impl LatestDispatchAttempt {
    #[cfg(test)]
    pub(crate) const fn absent() -> Self {
        Self { state: DispatchAttemptState::Absent }
    }

    #[cfg(test)]
    pub(crate) fn verified(
        latest_suite_id: NonZeroU64,
        progress: VerifiedProgress,
        superseded_suite_ids: BTreeSet<NonZeroU64>,
    ) -> Self {
        Self {
            state: DispatchAttemptState::Verified {
                latest_suite_id,
                progress,
                superseded_suite_ids,
            },
        }
    }

    const fn progress(&self) -> AttemptProgress {
        match &self.state {
            DispatchAttemptState::Absent => AttemptProgress::NoDispatch,
            DispatchAttemptState::Verified { progress, .. } => progress.as_attempt_progress(),
        }
    }

    fn failed_detail(&self) -> Option<&str> {
        match &self.state {
            DispatchAttemptState::Verified {
                progress: VerifiedProgress::Failed { detail },
                ..
            } => Some(detail.as_str()),
            _ => None,
        }
    }

    pub(crate) fn is_verified_dispatch_suite(&self, suite_id: u64) -> bool {
        let Some(nz) = NonZeroU64::new(suite_id) else {
            return false;
        };
        match &self.state {
            DispatchAttemptState::Absent => false,
            DispatchAttemptState::Verified { latest_suite_id, superseded_suite_ids, .. } => {
                nz == *latest_suite_id || superseded_suite_ids.contains(&nz)
            }
        }
    }

    /// Parse completeness-verified `workflow_dispatch` runs for `expected_head` from slurped
    /// `gh api --paginate --slurp repos/{owner}/{repo}/actions/workflows/ci.yml/runs?...` JSON.
    pub(crate) fn parse(raw_json: &str, expected_head: &FullGitSha) -> Result<Self, String> {
        let by_id = parse_workflow_run_pages(raw_json, expected_head)?;
        let (dispatch_suite_ids, matching_runs) =
            collect_matching_dispatch_runs(by_id, expected_head)?;
        let mut iter = matching_runs.into_iter();
        let Some(first) = iter.next() else {
            return Ok(Self { state: DispatchAttemptState::Absent });
        };
        let mut latest_key = first.order_key;
        let mut latest_suite_id = first.suite_id;
        let mut has_in_progress = first.outcome.is_none();
        let mut first_failed_conclusion = match first.outcome {
            Some(Err(conc)) => Some(conc),
            _ => None,
        };
        for run in iter {
            if run.order_key > latest_key {
                latest_key = run.order_key;
                latest_suite_id = run.suite_id;
                has_in_progress = run.outcome.is_none();
                first_failed_conclusion = match run.outcome {
                    Some(Err(conc)) => Some(conc),
                    _ => None,
                };
            } else if run.order_key == latest_key {
                if run.suite_id != latest_suite_id {
                    return Err(format!(
                        "GitHub workflow_dispatch runs for `{expected_head}` have conflicting `check_suite_id` values (`{latest_suite_id}` vs `{}`) at latest attempt ({}, {})",
                        run.suite_id, latest_key.0, latest_key.1
                    ));
                }
                match run.outcome {
                    None => has_in_progress = true,
                    Some(Ok(())) => {}
                    Some(Err(conc)) => {
                        first_failed_conclusion.get_or_insert(conc);
                    }
                }
            }
        }
        let superseded_suite_ids: BTreeSet<NonZeroU64> =
            dispatch_suite_ids.into_iter().filter(|&sid| sid != latest_suite_id).collect();
        let progress = if has_in_progress {
            VerifiedProgress::InProgress
        } else if let Some(conc) = first_failed_conclusion {
            VerifiedProgress::Failed {
                detail: format!("latest workflow_dispatch attempt finished with `{conc}`"),
            }
        } else {
            VerifiedProgress::Succeeded
        };
        Ok(Self {
            state: DispatchAttemptState::Verified {
                latest_suite_id,
                progress,
                superseded_suite_ids,
            },
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WhatIfCheckVerdict {
    Empty,
    Pending(Vec<String>),
    Passed,
    Failed(String),
}

/// Proof-carrying fully qualified Git ref (`refs/heads/...` or `refs/remotes/...`).
///
/// Prevents ambiguous abbreviated ref names from being passed to `git rev-parse`.
struct QualifiedGitRef(String);

impl QualifiedGitRef {
    fn local_head(branch: &GitBranchName) -> Self {
        Self(format!("refs/heads/{branch}"))
    }

    fn remote_tracking(remote: &GitRemoteName, branch: &GitBranchName) -> Self {
        Self(format!("refs/remotes/{remote}/{branch}"))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Proof-carrying canonical parent branch tip selected by [`resolve_parent_tip`].
///
/// Only constructible after reconciling local and remote parent tips via
/// [`ParentTipRelation`], and required as the sole parent input to [`verify_parent_is_ancestor`].
struct ResolvedParentTip(FullGitSha);

impl ResolvedParentTip {
    fn into_sha(self) -> FullGitSha {
        self.0
    }
}

/// Proof-carrying `(parent_head, branch_head)` pair verified via `git merge-base --is-ancestor`.
struct VerifiedParentAncestry {
    parent_head: FullGitSha,
    branch_head: FullGitSha,
}

impl VerifiedParentAncestry {
    const fn parent_head(&self) -> &FullGitSha {
        &self.parent_head
    }

    const fn branch_head(&self) -> &FullGitSha {
        &self.branch_head
    }
}

/// Proof-carrying grandparent base target (`GrandparentHead` or `ForkPoint`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrandparentTarget {
    GrandparentHead(FullGitSha),
    ForkPoint(FullGitSha),
}

impl GrandparentTarget {
    const fn kind(&self) -> ReparentTargetKind {
        match self {
            Self::GrandparentHead(_) => ReparentTargetKind::GrandparentHead,
            Self::ForkPoint(_) => ReparentTargetKind::ForkPoint,
        }
    }

    const fn sha(&self) -> &FullGitSha {
        match self {
            Self::GrandparentHead(sha) | Self::ForkPoint(sha) => sha,
        }
    }

    fn into_parts(self) -> (ReparentTargetKind, FullGitSha) {
        match self {
            Self::GrandparentHead(sha) => (ReparentTargetKind::GrandparentHead, sha),
            Self::ForkPoint(sha) => (ReparentTargetKind::ForkPoint, sha),
        }
    }
}

/// Proof-carrying Stage 1/2 selected base target distinguishing grandparent vs parent-prefix bases.
#[derive(Clone)]
enum SelectedTarget {
    Grandparent(GrandparentTarget),
    ParentPrefix(FullGitSha),
}

impl SelectedTarget {
    const fn sha(&self) -> &FullGitSha {
        match self {
            Self::Grandparent(target) => target.sha(),
            Self::ParentPrefix(sha) => sha,
        }
    }

    fn into_parts(self) -> (ReparentTargetKind, FullGitSha) {
        match self {
            Self::Grandparent(target) => target.into_parts(),
            Self::ParentPrefix(sha) => (ReparentTargetKind::ParentPrefix, sha),
        }
    }
}

/// Type-safe collapse plan making `plan.yaml` dependency removal on a `ParentPrefix` unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CollapsePlan {
    PromoteOntoGrandparent { target: GrandparentTarget, task_edge: Option<TaskEdge> },
    PromoteOntoParentPrefix { target_sha: FullGitSha },
}

impl CollapsePlan {
    fn try_new(
        selected: SelectedTarget,
        task_edge: Option<TaskEdge>,
        branch: &GitBranchName,
        parent: &GitBranchName,
    ) -> Result<Self, String> {
        match selected {
            SelectedTarget::Grandparent(target) => {
                Ok(Self::PromoteOntoGrandparent { target, task_edge })
            }
            SelectedTarget::ParentPrefix(target_sha) => {
                if task_edge.is_some() {
                    return Err(format!(
                        "refusing to remove `plan.yaml` dependency because `{branch}` still requires parent prefix `{target_sha}` of `{parent}`. Drop `--task` and `--dep` or remove the parent dependency first"
                    ));
                }
                Ok(Self::PromoteOntoParentPrefix { target_sha })
            }
        }
    }

    const fn target_kind(&self) -> ReparentTargetKind {
        match self {
            Self::PromoteOntoGrandparent { target, .. } => target.kind(),
            Self::PromoteOntoParentPrefix { .. } => ReparentTargetKind::ParentPrefix,
        }
    }

    const fn target_sha(&self) -> &FullGitSha {
        match self {
            Self::PromoteOntoGrandparent { target, .. } => target.sha(),
            Self::PromoteOntoParentPrefix { target_sha } => target_sha,
        }
    }

    const fn task_edge(&self) -> Option<&TaskEdge> {
        match self {
            Self::PromoteOntoGrandparent { task_edge, .. } => task_edge.as_ref(),
            Self::PromoteOntoParentPrefix { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceCommitMetadata {
    sha: FullGitSha,
    committer_name: String,
    committer_email: String,
    committer_timestamp: u64,
}

struct ReplayContext<'a> {
    repo_root: &'a Path,
    parent_head: &'a FullGitSha,
    branch_commits: &'a [SourceCommitMetadata],
}

/// Error returned when atomically allocating an exclusive temporary directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedTempDirError {
    AlreadyExists,
    Other(String),
}

/// Exclusively-owned temporary directory token created atomically via `fs::create_dir`.
///
/// Refuses to reuse any pre-existing directory path so `ArmedWorktreeGuard` can only
/// create and remove a detached worktree (`<owned>/wt`) inside a directory owned solely
/// by this invocation.
pub(crate) struct OwnedTempDir {
    path: PathBuf,
    worktree_dir: PathBuf,
}

impl OwnedTempDir {
    /// Atomically allocate a new exclusive directory under `base_dir` with bounded retries.
    pub(crate) fn create_exclusive_in(base_dir: &Path) -> Result<Self, String> {
        let pid = std::process::id();
        Self::create_exclusive_with(base_dir, 64, &mut || {
            let seq = WORKTREE_COUNTER.fetch_add(1, Ordering::Relaxed);
            format!("symbiote-try-reparent-{pid}-{seq}")
        })
    }

    pub(crate) fn create_exclusive_with(
        base_dir: &Path,
        max_attempts: usize,
        next_name: &mut dyn FnMut() -> String,
    ) -> Result<Self, String> {
        for _ in 0..max_attempts {
            let candidate = base_dir.join(next_name());
            match Self::create_exclusive_at(candidate) {
                Ok(dir) => return Ok(dir),
                Err(OwnedTempDirError::AlreadyExists) => {}
                Err(OwnedTempDirError::Other(err)) => return Err(err),
            }
        }
        Err(format!(
            "failed to allocate an exclusive temporary worktree directory under `{}` after {max_attempts} attempts",
            base_dir.display()
        ))
    }

    /// Atomically create a single exclusive directory at `path`, refusing existing paths.
    pub(crate) fn create_exclusive_at(path: PathBuf) -> Result<Self, OwnedTempDirError> {
        match fs::create_dir(&path) {
            Ok(()) => {
                let worktree_dir = path.join("wt");
                Ok(Self { path, worktree_dir })
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                Err(OwnedTempDirError::AlreadyExists)
            }
            Err(err) => Err(OwnedTempDirError::Other(format!(
                "failed to create exclusive temporary directory `{}`: {err}",
                path.display()
            ))),
        }
    }

    pub(crate) fn worktree_dir(&self) -> &Path {
        &self.worktree_dir
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

/// Unconditionally armed RAII guard owning one detached temporary worktree and its
/// shared `CARGO_TARGET_DIR`.
///
/// Requires an exclusively owned [`OwnedTempDir`] token and arms on construction before
/// invoking `git worktree add --detach`, eliminating any path collision or un-armed leak.
struct ArmedWorktreeGuard<'a, R: CommandRunner> {
    runner: &'a mut R,
    repo_root: &'a Path,
    worktree_dir: &'a Path,
    target_dir: PathBuf,
}

impl<'a, R: CommandRunner> ArmedWorktreeGuard<'a, R> {
    fn create_detached(
        runner: &'a mut R,
        repo_root: &'a Path,
        owned_dir: &'a OwnedTempDir,
        target_sha: &FullGitSha,
    ) -> Result<Self, String> {
        let worktree_dir = owned_dir.worktree_dir();
        let guard =
            Self { runner, repo_root, worktree_dir, target_dir: worktree_dir.join("target") };
        let wt_str = guard.worktree_dir.to_string_lossy();
        drop(run_checked(
            guard.runner,
            "git",
            &["worktree", "add", "--detach", &wt_str, target_sha.as_str()],
            guard.repo_root,
        )?);
        Ok(guard)
    }

    const fn worktree_dir(&self) -> &'a Path {
        self.worktree_dir
    }

    fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    const fn runner(&mut self) -> &mut R {
        self.runner
    }

    fn reset_to(&mut self, target_sha: &FullGitSha) -> Result<(), String> {
        drop(run_checked(
            self.runner,
            "git",
            &["checkout", "--detach", "--force", target_sha.as_str()],
            self.worktree_dir,
        )?);
        drop(run_checked(
            self.runner,
            "git",
            &["clean", "-fdx", "-e", "/target"],
            self.worktree_dir,
        )?);
        Ok(())
    }
}

impl<R: CommandRunner> Drop for ArmedWorktreeGuard<'_, R> {
    fn drop(&mut self) {
        remove_temp_worktree(self.runner, self.repo_root, self.worktree_dir);
    }
}

/// Entrypoint for `cargo xtask try-reparent`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    run_with_temp_root(repo_root, extra_args, &env::temp_dir())
}

fn run_with_temp_root(
    repo_root: &Path,
    extra_args: &[String],
    temp_root: &Path,
) -> Result<(), String> {
    let mut runner = SystemCommandRunner::new(GateKind::Mutation);
    let owned_dir = OwnedTempDir::create_exclusive_in(temp_root)?;
    let env_bin = env::var("DAG_CHART_BIN").ok();
    let dag_chart_bin = resolve_dag_chart_bin(env_bin.as_deref());
    run_and_print(repo_root, extra_args, &owned_dir, dag_chart_bin, &mut runner)
}

fn resolve_dag_chart_bin(override_val: Option<&str>) -> &str {
    override_val.unwrap_or(DEFAULT_DAG_CHART_BIN)
}

pub(crate) fn run_and_print(
    repo_root: &Path,
    extra_args: &[String],
    owned_dir: &OwnedTempDir,
    dag_chart_bin: &str,
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    let outcome = run_with_runner(repo_root, extra_args, owned_dir, dag_chart_bin, runner)?;
    print!("{}", format_outcome(&outcome));
    Ok(())
}

/// Parse CLI arguments for `cargo xtask try-reparent`.
pub(crate) fn parse_args(extra_args: &[String]) -> Result<TryReparentArgs, String> {
    let mut raw_branch: Option<&str> = None;
    let mut raw_onto: Option<&str> = None;
    let mut raw_parent: Option<&str> = None;
    let mut raw_remote: Option<&str> = None;
    let mut raw_task: Option<&str> = None;
    let mut raw_dep: Option<&str> = None;
    let mut push_what_if = false;
    let mut collapse = false;
    let mut bisect_parent_prefix = false;

    let mut idx = 0usize;
    while idx < extra_args.len() {
        let arg = extra_args[idx].as_str();
        if arg == "--push-what-if" {
            push_what_if = true;
            idx += 1;
        } else if arg == "--collapse" {
            collapse = true;
            push_what_if = true;
            idx += 1;
        } else if arg == "--bisect-parent-prefix" {
            bisect_parent_prefix = true;
            idx += 1;
        } else if let Some((slot, label, consumed)) = parse_opt_value(
            arg,
            extra_args.get(idx + 1).map(String::as_str),
            &mut raw_onto,
            &mut raw_parent,
            &mut raw_remote,
            &mut raw_task,
            &mut raw_dep,
        )? {
            set_unique_flag(slot, label, consumed.0)?;
            idx += consumed.1;
        } else if arg.starts_with('-') {
            return Err(format!(
                "unsupported try-reparent argument: `{arg}` (usage: cargo xtask {CLI_USAGE_SPEC})"
            ));
        } else {
            set_unique_flag(&mut raw_branch, "<BRANCH>", arg)?;
            idx += 1;
        }
    }

    build_validated_args(
        raw_branch,
        raw_onto,
        raw_parent,
        raw_remote,
        raw_task,
        raw_dep,
        push_what_if,
        collapse,
        bisect_parent_prefix,
    )
}

#[expect(
    clippy::type_complexity,
    reason = "borrowing the five optional CLI flag slots avoids duplicating option parsing"
)]
fn parse_opt_value<'a, 'b>(
    arg: &'a str,
    next: Option<&'a str>,
    raw_onto: &'b mut Option<&'a str>,
    raw_parent: &'b mut Option<&'a str>,
    raw_remote: &'b mut Option<&'a str>,
    raw_task: &'b mut Option<&'a str>,
    raw_dep: &'b mut Option<&'a str>,
) -> Result<Option<(&'b mut Option<&'a str>, &'static str, (&'a str, usize))>, String> {
    let (slot, label, inline) = if arg == "--onto" {
        (raw_onto, "--onto", None)
    } else if let Some(val) = arg.strip_prefix("--onto=") {
        (raw_onto, "--onto", Some(val))
    } else if arg == "--parent" {
        (raw_parent, "--parent", None)
    } else if let Some(val) = arg.strip_prefix("--parent=") {
        (raw_parent, "--parent", Some(val))
    } else if arg == "--remote" {
        (raw_remote, "--remote", None)
    } else if let Some(val) = arg.strip_prefix("--remote=") {
        (raw_remote, "--remote", Some(val))
    } else if arg == "--task" {
        (raw_task, "--task", None)
    } else if let Some(val) = arg.strip_prefix("--task=") {
        (raw_task, "--task", Some(val))
    } else if arg == "--dep" {
        (raw_dep, "--dep", None)
    } else if let Some(val) = arg.strip_prefix("--dep=") {
        (raw_dep, "--dep", Some(val))
    } else {
        return Ok(None);
    };

    if let Some(val) = inline {
        Ok(Some((slot, label, (val, 1))))
    } else {
        let val = next.ok_or_else(|| {
            format!("`{label}` requires a value (usage: cargo xtask {CLI_USAGE_SPEC})")
        })?;
        Ok(Some((slot, label, (val, 2))))
    }
}

fn set_unique_flag<'a>(
    slot: &mut Option<&'a str>,
    label: &str,
    value: &'a str,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `{label}` argument (usage: cargo xtask {CLI_USAGE_SPEC})"));
    }
    *slot = Some(value);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "final validation builder consumes all parsed raw CLI flags in one place"
)]
fn build_validated_args(
    raw_branch: Option<&str>,
    raw_onto: Option<&str>,
    raw_parent: Option<&str>,
    raw_remote: Option<&str>,
    raw_task: Option<&str>,
    raw_dep: Option<&str>,
    push_what_if: bool,
    collapse: bool,
    bisect_parent_prefix: bool,
) -> Result<TryReparentArgs, String> {
    let branch_str = raw_branch
        .ok_or_else(|| format!("missing `<BRANCH>` (usage: cargo xtask {CLI_USAGE_SPEC})"))?;
    let branch = GitBranchName::try_new(branch_str.to_owned())
        .map_err(|err| format!("invalid `<BRANCH>` `{branch_str}`: {err}"))?;

    let onto_str = raw_onto.ok_or_else(|| {
        format!("missing `--onto <GRANDPARENT>` (usage: cargo xtask {CLI_USAGE_SPEC})")
    })?;
    let grandparent = GitBranchName::try_new(onto_str.to_owned())
        .map_err(|err| format!("invalid `--onto` branch `{onto_str}`: {err}"))?;

    if branch == grandparent {
        return Err(format!("`<BRANCH>` and `--onto` must differ (both are `{branch}`)"));
    }

    let parent = match raw_parent {
        Some(value) => {
            let parsed = GitBranchName::try_new(value.to_owned())
                .map_err(|err| format!("invalid `--parent` branch `{value}`: {err}"))?;
            validate_distinct_parent(&branch, &grandparent, &parsed)?;
            Some(parsed)
        }
        None => None,
    };

    let remote_str = raw_remote.unwrap_or(DEFAULT_REMOTE);
    let remote = GitRemoteName::try_new(remote_str.to_owned())
        .map_err(|err| format!("invalid `--remote` name `{remote_str}`: {err}"))?;

    let task_edge = match (raw_task, raw_dep) {
        (None, None) => None,
        (Some(t), Some(d)) => {
            if !collapse {
                return Err(format!(
                    "`--task` and `--dep` require `--collapse` (usage: cargo xtask {CLI_USAGE_SPEC})"
                ));
            }
            let task = TaskId::try_new(t.to_owned())
                .map_err(|err| format!("invalid `--task` ID `{t}`: {err}"))?;
            let dep = TaskId::try_new(d.to_owned())
                .map_err(|err| format!("invalid `--dep` ID `{d}`: {err}"))?;
            Some(TaskEdge::try_new(task, dep)?)
        }
        _ => {
            return Err(format!(
                "`--task` and `--dep` must be provided together (usage: cargo xtask {CLI_USAGE_SPEC})"
            ));
        }
    };

    let mode = if collapse {
        TryReparentMode::Collapse { task_edge }
    } else if push_what_if {
        TryReparentMode::PushWhatIf
    } else {
        TryReparentMode::Local
    };

    Ok(TryReparentArgs { branch, grandparent, parent, remote, mode, bisect_parent_prefix })
}

fn validate_distinct_parent(
    branch: &GitBranchName,
    grandparent: &GitBranchName,
    parent: &GitBranchName,
) -> Result<(), String> {
    if parent == branch || parent == grandparent {
        return Err(format!(
            "parent branch `{parent}` must differ from both `<BRANCH>` (`{branch}`) and `--onto` (`{grandparent}`)"
        ));
    }
    Ok(())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3u64);
    }
    hash
}

/// Evaluate paginated GitHub check runs on a reparented HEAD against required grandparent
/// checks, scoped to the latest verified `workflow_dispatch` attempt.
#[cfg(test)]
pub(crate) fn evaluate_what_if_check_runs(
    check_runs_json: &str,
    commit: &FullGitSha,
    required_checks: &BTreeSet<String>,
    attempt: &LatestDispatchAttempt,
) -> Result<WhatIfCheckVerdict, String> {
    let complete = CompleteCheckRuns::parse(check_runs_json, commit)?;
    Ok(evaluate_complete_what_if_check_runs(&complete, required_checks, attempt))
}

fn collect_active_attempt_runs<'a>(
    complete: &'a CompleteCheckRuns,
    latest_suite_id: NonZeroU64,
    attempt: &LatestDispatchAttempt,
) -> Vec<&'a RawCommitCheckRun> {
    complete
        .check_runs
        .iter()
        .filter(|run| {
            let run_suite_id = run.check_suite.as_ref().map(|s| s.id);
            let run_is_dispatch =
                run_suite_id.is_some_and(|sid| attempt.is_verified_dispatch_suite(sid));
            matches!(
                classify_suite_attempt(Some(latest_suite_id.get()), run_suite_id, run_is_dispatch),
                AttemptInclusion::LatestAttempt
            )
        })
        .collect()
}

fn evaluate_complete_what_if_check_runs(
    complete: &CompleteCheckRuns,
    required_checks: &BTreeSet<String>,
    attempt: &LatestDispatchAttempt,
) -> WhatIfCheckVerdict {
    let active_runs = match &attempt.state {
        DispatchAttemptState::Absent => Vec::new(),
        DispatchAttemptState::Verified { latest_suite_id, .. } => {
            collect_active_attempt_runs(complete, *latest_suite_id, attempt)
        }
    };

    let mut passing_check_run_names = BTreeSet::new();
    for &run in &active_runs {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        if classify_check_run_outcome(status, conclusion) == CheckRunOutcomeClass::CompletedSuccess
            && classify_check_run_role(name) != CheckRunRole::FailFastHelper
        {
            passing_check_run_names.insert(name);
        }
    }

    let mut passed_names = BTreeSet::new();
    let mut pending_names = Vec::new();
    let mut first_failure: Option<String> = None;
    let mut ignored_verified_dispatch_check = false;
    for &run in &active_runs {
        let name = run.name.trim();
        let status = run.status.trim();
        let conclusion = run.conclusion.as_deref().map_or("", str::trim);
        if status.eq_ignore_ascii_case("completed") {
            let outcome = classify_check_run_outcome(status, conclusion);
            let role = classify_check_run_role(name);
            let is_required = required_checks.contains(name);
            let has_same_name_passing_run = passing_check_run_names.contains(name);
            match decide_head_check_run(
                outcome,
                role,
                HeadCheckScope::WorkflowDispatchWhatIf,
                is_required,
                has_same_name_passing_run,
            ) {
                HeadCheckRunDecision::Pass => {
                    passed_names.insert(name.to_owned());
                }
                HeadCheckRunDecision::Ignore => {
                    ignored_verified_dispatch_check = true;
                }
                HeadCheckRunDecision::Reject => {
                    first_failure.get_or_insert_with(|| {
                        format!("what-if CI check `{name}` finished with `{conclusion}`")
                    });
                }
            }
        } else {
            pending_names.push(format!("{name} ({status})"));
        }
    }

    let mut missing: Vec<String> = if active_runs.is_empty() {
        Vec::new()
    } else {
        required_checks.iter().filter(|req| !passed_names.contains(*req)).cloned().collect()
    };
    if ignored_verified_dispatch_check && missing.is_empty() && passed_names.is_empty() {
        missing.push("awaiting verification gates for workflow_dispatch run".to_owned());
    }

    let evidence = classify_check_evidence(
        pending_names.len(),
        usize::from(first_failure.is_some()),
        missing.len(),
        passed_names.len(),
    );
    let progress = attempt.progress();
    let attempt_failed_detail = attempt.failed_detail();
    match summarize_attempt_verdict(progress, evidence) {
        WhatIfVerdictKind::Empty => WhatIfCheckVerdict::Empty,
        WhatIfVerdictKind::Passed => WhatIfCheckVerdict::Passed,
        WhatIfVerdictKind::Pending => {
            let items = if !pending_names.is_empty() {
                pending_names
            } else if progress == AttemptProgress::CompletedSuccess && !missing.is_empty() {
                missing
            } else {
                vec!["awaiting latest workflow_dispatch attempt completion".to_owned()]
            };
            WhatIfCheckVerdict::Pending(items)
        }
        WhatIfVerdictKind::Failed => {
            let reason = match first_failure {
                Some(reason) => reason,
                None => attempt_failed_detail.unwrap_or("what-if CI failed").to_owned(),
            };
            WhatIfCheckVerdict::Failed(reason)
        }
    }
}

/// Proof token witnessing that `remote`'s effective fetch and push URLs are
/// single, identical, and match the GitHub repository resolved by `gh`.
///
/// Retains the verified URL so subsequent remote Git operations bind an
/// ephemeral `GIT_CONFIG_COUNT` alias instead of re-reading mutable remote config.
struct VerifiedGitHubRemote {
    repo_nwo: String,
    verified_url: String,
}

impl VerifiedGitHubRemote {
    fn verify(
        runner: &mut impl CommandRunner,
        repo_root: &Path,
        remote: &GitRemoteName,
    ) -> Result<Self, String> {
        let repo_nwo = parse_repo_nwo(&run_checked(
            runner,
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            repo_root,
        )?)?;
        let verified_url = verify_remote_matches_gh_repo(runner, repo_root, remote, &repo_nwo)?;
        Ok(Self { repo_nwo, verified_url })
    }

    fn repo_nwo(&self) -> &str {
        &self.repo_nwo
    }

    fn gh_repo_arg(&self) -> String {
        format!("github.com/{}", self.repo_nwo)
    }

    fn run_git(
        &self,
        runner: &mut impl CommandRunner,
        repo_root: &Path,
        args: &[&str],
    ) -> Result<CommandOutput, String> {
        run_with_verified_remote(runner, repo_root, &self.verified_url, args)
    }

    fn run_git_checked(
        &self,
        runner: &mut impl CommandRunner,
        repo_root: &Path,
        args: &[&str],
    ) -> Result<String, String> {
        run_checked_with_verified_remote(runner, repo_root, &self.verified_url, args)
    }
}

/// Execution mode bound to a [`VerifiedGitHubRemote`] proof token whenever
/// hosted GitHub queries or remote mutations are enabled.
enum VerifiedMode {
    Local,
    PushWhatIf(VerifiedGitHubRemote),
    Collapse { remote: VerifiedGitHubRemote, task_edge: Option<TaskEdge> },
}

impl VerifiedMode {
    const fn verified_remote(&self) -> Option<&VerifiedGitHubRemote> {
        match self {
            Self::Local => None,
            Self::PushWhatIf(remote) | Self::Collapse { remote, .. } => Some(remote),
        }
    }
}

/// Execute `try-reparent` with an injected [`CommandRunner`].
pub(crate) fn run_with_runner(
    repo_root: &Path,
    extra_args: &[String],
    owned_dir: &OwnedTempDir,
    dag_chart_bin: &str,
    runner: &mut impl CommandRunner,
) -> Result<TryReparentOutcome, String> {
    let args = parse_args(extra_args)?;
    let verified_mode = match &args.mode {
        TryReparentMode::Local => VerifiedMode::Local,
        TryReparentMode::PushWhatIf => {
            VerifiedMode::PushWhatIf(VerifiedGitHubRemote::verify(runner, repo_root, &args.remote)?)
        }
        TryReparentMode::Collapse { task_edge } => {
            let _preflight = verify_collapse_local_guards(
                runner,
                repo_root,
                &args.branch,
                task_edge.is_some(),
                dag_chart_bin,
            )?;
            VerifiedMode::Collapse {
                remote: VerifiedGitHubRemote::verify(runner, repo_root, &args.remote)?,
                task_edge: task_edge.clone(),
            }
        }
    };
    let verified_remote = verified_mode.verified_remote();
    let parent = resolve_parent_branch(runner, repo_root, &args, verified_remote)?;

    let (grandparent_head, has_remote) = resolve_grandparent_sha(
        runner,
        repo_root,
        &args.remote,
        &args.grandparent,
        verified_remote,
    )?;
    let parent_tip =
        resolve_parent_sha(runner, repo_root, &args.remote, &parent, has_remote, verified_remote)?;
    let branch_ref = QualifiedGitRef::local_head(&args.branch);
    let branch_head = resolve_ref_sha(runner, repo_root, &branch_ref)?;
    let ancestry = verify_parent_is_ancestor(
        runner,
        repo_root,
        &args.branch,
        &parent,
        parent_tip,
        branch_head,
    )?;
    let fork_point = parse_fetched_sha(
        &run_checked(
            runner,
            "git",
            &["merge-base", ancestry.parent_head().as_str(), grandparent_head.as_str()],
            repo_root,
        )?,
        "git merge-base",
    )?;

    let branch_commits = read_source_commit_metadata(runner, repo_root, &ancestry)?;
    if branch_commits.is_empty() {
        return Err(format!(
            "branch `{}` has no commits beyond parent `{parent}` (`{}`)",
            args.branch,
            ancestry.parent_head()
        ));
    }

    let replay_ctx = ReplayContext {
        repo_root,
        parent_head: ancestry.parent_head(),
        branch_commits: &branch_commits,
    };
    let first_target_ts = read_commit_timestamp(runner, repo_root, &grandparent_head)?;
    let mut wt_guard =
        ArmedWorktreeGuard::create_detached(runner, repo_root, owned_dir, &grandparent_head)?;

    let (selected_target, reparented_head) = select_and_stage2_local(
        &mut wt_guard,
        &replay_ctx,
        &grandparent_head,
        first_target_ts,
        &fork_point,
        args.bisect_parent_prefix,
    )?;

    finish_after_local_stage2(
        &mut wt_guard,
        &args,
        &verified_mode,
        &parent,
        ancestry.branch_head(),
        dag_chart_bin,
        selected_target,
        reparented_head,
        branch_commits.len(),
        repo_root,
    )
}

fn resolve_parent_branch(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    args: &TryReparentArgs,
    verified: Option<&VerifiedGitHubRemote>,
) -> Result<GitBranchName, String> {
    if let Some(parent) = &args.parent {
        return Ok(parent.clone());
    }
    let mut gh_args = vec!["pr", "view", args.branch.as_str()];
    let hosted_repo = verified.map(VerifiedGitHubRemote::gh_repo_arg);
    if let Some(repo) = hosted_repo.as_deref() {
        gh_args.extend(["--repo", repo]);
    }
    gh_args.extend(["--json", "baseRefName", "--jq", ".baseRefName"]);
    let out = run_checked(runner, "gh", &gh_args, repo_root).map_err(|err| {
        format!(
            "could not infer parent branch for `{}` from GitHub PR (pass `--parent <PARENT>` explicitly): {err}",
            args.branch
        )
    })?;
    let parsed = GitBranchName::try_new(out.trim().to_owned())
        .map_err(|err| format!("invalid inferred parent branch `{}`: {err}", out.trim()))?;
    validate_distinct_parent(&args.branch, &args.grandparent, &parsed)?;
    Ok(parsed)
}

fn resolve_ref_sha(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    ref_name: &QualifiedGitRef,
) -> Result<FullGitSha, String> {
    let out = run_checked(runner, "git", &["rev-parse", "--verify", ref_name.as_str()], repo_root)?;
    parse_fetched_sha(&out, ref_name.as_str())
}

fn remote_is_configured(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
) -> Result<bool, String> {
    let out = runner.run("git", &["remote", "get-url", remote.as_str()], repo_root)?;
    Ok(out.success())
}

fn has_non_hint_stderr(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with("hint:")
    })
}

fn resolve_optional_ref_sha(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    ref_name: &QualifiedGitRef,
) -> Result<Option<FullGitSha>, String> {
    let out =
        runner.run("git", &["rev-parse", "--verify", "--quiet", ref_name.as_str()], repo_root)?;
    if out.success() {
        return Ok(Some(parse_fetched_sha(&out.stdout, ref_name.as_str())?));
    }
    if out.status_code == Some(1) && !has_non_hint_stderr(&out.stderr) {
        return Ok(None);
    }
    Err(format!("failed to inspect ref `{}`: {}", ref_name.as_str(), out.stderr.trim()))
}

fn remote_branch_exists(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    verified: Option<&VerifiedGitHubRemote>,
    branch: &GitBranchName,
) -> Result<bool, String> {
    let remote_head = QualifiedGitRef::local_head(branch);
    let out = match verified {
        Some(v) => v.run_git(
            runner,
            repo_root,
            &["ls-remote", "--exit-code", "--heads", VERIFIED_REMOTE_SLOT, remote_head.as_str()],
        )?,
        None => runner.run(
            "git",
            &["ls-remote", "--exit-code", "--heads", remote.as_str(), remote_head.as_str()],
            repo_root,
        )?,
    };
    if out.success() {
        return Ok(true);
    }
    if out.status_code == Some(2) && !has_non_hint_stderr(&out.stderr) {
        return Ok(false);
    }
    Err(format!(
        "failed to probe remote `{remote}` for `{}`: {}",
        remote_head.as_str(),
        out.stderr.trim()
    ))
}

fn is_git_ancestor(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    ancestor: &FullGitSha,
    descendant: &FullGitSha,
) -> Result<bool, String> {
    let out = runner.run(
        "git",
        &["merge-base", "--is-ancestor", ancestor.as_str(), descendant.as_str()],
        repo_root,
    )?;
    if out.success() {
        return Ok(true);
    }
    if out.status_code == Some(1) && !has_non_hint_stderr(&out.stderr) {
        return Ok(false);
    }
    Err(format!("failed to check ancestry `{ancestor}..{descendant}`: {}", out.stderr.trim()))
}

fn fetch_remote_branch(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    verified: Option<&VerifiedGitHubRemote>,
    branch: &GitBranchName,
) -> Result<(), String> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    match verified {
        Some(v) => {
            drop(v.run_git_checked(
                runner,
                repo_root,
                &["fetch", "--no-tags", "--refmap=", VERIFIED_REMOTE_SLOT, &refspec],
            )?);
        }
        None => {
            drop(run_checked(
                runner,
                "git",
                &["fetch", "--no-tags", "--refmap=", remote.as_str(), &refspec],
                repo_root,
            )?);
        }
    }
    Ok(())
}

fn verify_parent_is_ancestor(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    branch: &GitBranchName,
    parent: &GitBranchName,
    parent_tip: ResolvedParentTip,
    branch_head: FullGitSha,
) -> Result<VerifiedParentAncestry, String> {
    let parent_head = parent_tip.into_sha();
    if !is_git_ancestor(runner, repo_root, &parent_head, &branch_head)? {
        return Err(format!(
            "parent `{parent}` (`{parent_head}`) is not an ancestor of branch `{branch}` (`{branch_head}`). Rebase or pass the current `--parent` before running `try-reparent`"
        ));
    }
    Ok(VerifiedParentAncestry { parent_head, branch_head })
}

fn read_source_commit_metadata(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    ancestry: &VerifiedParentAncestry,
) -> Result<Vec<SourceCommitMetadata>, String> {
    let branch_range = format!("{}..{}", ancestry.parent_head(), ancestry.branch_head());
    parse_source_commit_metadata_lines(&run_checked(
        runner,
        "git",
        &[
            "-c",
            "i18n.commitEncoding=UTF-8",
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "log",
            "--reverse",
            SOURCE_COMMIT_LOG_FORMAT,
            &branch_range,
        ],
        repo_root,
    )?)
}

fn resolve_grandparent_sha(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    grandparent: &GitBranchName,
    verified: Option<&VerifiedGitHubRemote>,
) -> Result<(FullGitSha, bool), String> {
    let has_remote = verified.is_some() || remote_is_configured(runner, repo_root, remote)?;
    let remote_ref = QualifiedGitRef::remote_tracking(remote, grandparent);
    if has_remote {
        fetch_remote_branch(runner, repo_root, remote, verified, grandparent)?;
        let sha = resolve_ref_sha(runner, repo_root, &remote_ref)?;
        return Ok((sha, true));
    }
    let local_ref = QualifiedGitRef::local_head(grandparent);
    let sha = match resolve_ref_sha(runner, repo_root, &remote_ref) {
        Ok(sha) => sha,
        Err(_) => resolve_ref_sha(runner, repo_root, &local_ref)?,
    };
    Ok((sha, false))
}

fn resolve_parent_sha(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    remote: &GitRemoteName,
    parent: &GitBranchName,
    has_remote: bool,
    verified: Option<&VerifiedGitHubRemote>,
) -> Result<ResolvedParentTip, String> {
    let local_ref = QualifiedGitRef::local_head(parent);
    let remote_ref = QualifiedGitRef::remote_tracking(remote, parent);
    let local_sha = resolve_optional_ref_sha(runner, repo_root, &local_ref)?;
    let remote_sha = if has_remote {
        if remote_branch_exists(runner, repo_root, remote, verified, parent)? {
            fetch_remote_branch(runner, repo_root, remote, verified, parent)?;
            Some(resolve_ref_sha(runner, repo_root, &remote_ref)?)
        } else {
            None
        }
    } else {
        resolve_optional_ref_sha(runner, repo_root, &remote_ref)?
    };

    let relation = match (&local_sha, &remote_sha) {
        (Some(_), None) => ParentTipRelation::LocalOnly,
        (None, Some(_)) => ParentTipRelation::RemoteOnly,
        (None, None) => {
            return Err(format!(
                "parent branch `{parent}` was not found at `{}` or `{}`",
                local_ref.as_str(),
                remote_ref.as_str()
            ));
        }
        (Some(local), Some(rem)) => {
            if local == rem {
                ParentTipRelation::Equal
            } else if is_git_ancestor(runner, repo_root, local, rem)? {
                ParentTipRelation::RemoteAhead
            } else if is_git_ancestor(runner, repo_root, rem, local)? {
                ParentTipRelation::LocalAhead
            } else {
                ParentTipRelation::Diverged
            }
        }
    };
    match (resolve_parent_tip(relation), local_sha, remote_sha) {
        (ParentTipChoice::UseLocal, Some(local), _) => Ok(ResolvedParentTip(local)),
        (ParentTipChoice::UseRemote, _, Some(rem)) => Ok(ResolvedParentTip(rem)),
        _ => Err(format!(
            "parent branch `{parent}` diverged between local `{}` and remote `{}`. Reconcile the parent branch before running `try-reparent`",
            local_ref.as_str(),
            remote_ref.as_str()
        )),
    }
}

fn parse_unix_timestamp(raw: &str, label: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|err| format!("invalid commit timestamp for `{label}`: {err}"))
}

fn parse_source_commit_metadata_lines(raw: &str) -> Result<Vec<SourceCommitMetadata>, String> {
    let mut commits = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split('\x1f');
        let (Some(raw_sha), Some(raw_name), Some(raw_email), Some(raw_ts), None) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("malformed source commit metadata record `{trimmed}`"));
        };
        let sha = FullGitSha::try_new(raw_sha.trim().to_ascii_lowercase())
            .map_err(|err| format!("invalid source commit SHA `{}`: {err}", raw_sha.trim()))?;
        let committer_name = raw_name.trim().to_owned();
        let committer_email = raw_email.trim().to_owned();
        if committer_name.is_empty() || committer_email.is_empty() {
            return Err(format!(
                "missing committer identity in source commit metadata for `{sha}`"
            ));
        }
        let committer_timestamp = parse_unix_timestamp(raw_ts, sha.as_str())?;
        commits.push(SourceCommitMetadata {
            sha,
            committer_name,
            committer_email,
            committer_timestamp,
        });
    }
    Ok(commits)
}

fn read_commit_timestamp(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    commit_sha: &FullGitSha,
) -> Result<u64, String> {
    let raw = run_checked(
        runner,
        "git",
        &[
            "-c",
            "i18n.commitEncoding=UTF-8",
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "show",
            "-s",
            "--format=%ct",
            commit_sha.as_str(),
        ],
        repo_root,
    )?;
    parse_unix_timestamp(&raw, commit_sha.as_str())
}

fn confirm_cherry_pick_conflict_or_empty(
    runner: &mut impl CommandRunner,
    wt: &Path,
) -> Result<bool, String> {
    let unmerged = run_checked(runner, "git", &["ls-files", "-u"], wt)?;
    if !unmerged.trim().is_empty() {
        return Ok(true);
    }
    let cph = runner.run("git", &["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"], wt)?;
    if cph.status_code == Some(1) && !has_non_hint_stderr(&cph.stderr) {
        return Ok(false);
    }
    if !cph.success() {
        return Err(format!(
            "failed to inspect `CHERRY_PICK_HEAD` after `git cherry-pick` exit 1: {}",
            cph.stderr.trim()
        ));
    }
    let cached = runner.run("git", &["diff", "--cached", "--quiet", "HEAD"], wt)?;
    if cached.success() {
        return Ok(true);
    }
    if cached.status_code == Some(1) && !has_non_hint_stderr(&cached.stderr) {
        return Ok(false);
    }
    Err(format!(
        "failed to inspect staged diff after `git cherry-pick` exit 1: {}",
        cached.stderr.trim()
    ))
}

fn replay_into_checked_out_worktree(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    ctx: &ReplayContext<'_>,
    initial_prev_ts: u64,
) -> Result<Option<FullGitSha>, String> {
    let wt = guard.worktree_dir();
    let mut prev_ts = initial_prev_ts;
    for commit in ctx.branch_commits {
        let replay_ts = next_deterministic_committer_timestamp(prev_ts, commit.committer_timestamp);
        prev_ts = replay_ts;
        let committer_date = format!("@{replay_ts} +0000");
        let envs = [
            ("GIT_COMMITTER_NAME", commit.committer_name.as_str()),
            ("GIT_COMMITTER_EMAIL", commit.committer_email.as_str()),
            ("GIT_COMMITTER_DATE", committer_date.as_str()),
        ];
        let pick = guard.runner().run_with_env(
            "git",
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "rerere.enabled=false",
                "-c",
                "i18n.commitEncoding=UTF-8",
                "-c",
                "i18n.logOutputEncoding=UTF-8",
                "cherry-pick",
                commit.sha.as_str(),
            ],
            wt,
            &envs,
        )?;
        let confirmed_conflict = if pick.status_code == Some(1) {
            confirm_cherry_pick_conflict_or_empty(guard.runner(), wt)?
        } else {
            false
        };
        match classify_replay_exit(pick.status_code, confirmed_conflict) {
            ReplayExit::Applied => {}
            ReplayExit::Conflict => {
                let abort = guard.runner().run("git", &["cherry-pick", "--abort"], wt)?;
                if !abort.success() {
                    return Err(format!(
                        "`git cherry-pick --abort` failed after conflict on `{}` (status {:?}): {}",
                        commit.sha,
                        abort.status_code,
                        abort.stderr.trim()
                    ));
                }
                return Ok(None);
            }
            ReplayExit::Infrastructure => {
                drop(guard.runner().run("git", &["cherry-pick", "--abort"], wt));
                return Err(format!(
                    "`git cherry-pick` hit an infrastructure error on `{}` (status {:?}): {}",
                    commit.sha,
                    pick.status_code,
                    pick.stderr.trim()
                ));
            }
        }
    }

    let head = parse_fetched_sha(
        &run_checked(guard.runner(), "git", &["rev-parse", "HEAD"], wt)?,
        "reparented HEAD",
    )?;
    Ok(Some(head))
}

fn try_stage1_replay(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    ctx: &ReplayContext<'_>,
    target_sha: &FullGitSha,
) -> Result<Option<FullGitSha>, String> {
    let prev_ts = read_commit_timestamp(guard.runner(), ctx.repo_root, target_sha)?;
    guard.reset_to(target_sha)?;
    replay_into_checked_out_worktree(guard, ctx, prev_ts)
}

fn run_cargo_xtask(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    sub_args: &[&str],
) -> Result<(), String> {
    let target_dir = guard.target_dir().to_string_lossy().into_owned();
    let wt = guard.worktree_dir();
    let mut cargo_args = Vec::with_capacity(sub_args.len() + 1);
    cargo_args.push("xtask");
    cargo_args.extend_from_slice(sub_args);
    drop(run_checked_with_env(
        guard.runner(),
        "cargo",
        &cargo_args,
        wt,
        &[("CARGO_TARGET_DIR", target_dir.as_str())],
    )?);
    Ok(())
}

enum LocalCheckOutcome {
    Passed,
    Rejected(String),
}

fn run_cargo_xtask_check(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
) -> Result<LocalCheckOutcome, String> {
    let target_dir = guard.target_dir().to_string_lossy().into_owned();
    let wt = guard.worktree_dir();
    let out = guard.runner().run_with_env(
        "cargo",
        &["xtask", "check"],
        wt,
        &[("CARGO_TARGET_DIR", target_dir.as_str())],
    )?;
    match classify_gate_exit(out.status_code) {
        GateExit::Passed => Ok(LocalCheckOutcome::Passed),
        GateExit::Rejected => {
            let detail = out.stderr.trim();
            Ok(LocalCheckOutcome::Rejected(format!(
                "`cargo xtask check` rejected candidate: {detail}"
            )))
        }
        GateExit::Infrastructure => {
            let note = if out.status_code == Some(101) {
                " (outer Cargo build or environment failure before xtask completed)"
            } else {
                ""
            };
            Err(format!(
                "`cargo xtask check` hit an infrastructure error{note} (status {:?}): {}",
                out.status_code,
                out.stderr.trim()
            ))
        }
    }
}

fn select_and_stage2_local(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    ctx: &ReplayContext<'_>,
    grandparent_head: &FullGitSha,
    grandparent_ts: u64,
    fork_point: &FullGitSha,
    bisect_parent_prefix: bool,
) -> Result<(SelectedTarget, FullGitSha), String> {
    let mut candidates =
        vec![(GrandparentTarget::GrandparentHead(grandparent_head.clone()), Some(grandparent_ts))];
    if fork_point != grandparent_head {
        candidates.push((GrandparentTarget::ForkPoint(fork_point.clone()), None));
    }

    let mut last_failure = String::new();
    let mut fork_point_tried = fork_point == grandparent_head;
    for (candidate, prechecked_ts) in candidates {
        if candidate.kind() == ReparentTargetKind::ForkPoint {
            fork_point_tried = true;
        }
        let replayed = match prechecked_ts {
            Some(ts) => replay_into_checked_out_worktree(guard, ctx, ts)?,
            None => try_stage1_replay(guard, ctx, candidate.sha())?,
        };
        match replayed {
            None => {
                last_failure = format!(
                    "Stage 1 clean-apply conflict replaying onto `{}` (`{}`)",
                    candidate.kind().as_str(),
                    candidate.sha(),
                );
            }
            Some(reparented_head) => {
                if let LocalCheckOutcome::Rejected(err) = run_cargo_xtask_check(guard)? {
                    if !bisect_parent_prefix {
                        return Err(format!("Stage 2 local `cargo xtask check` failed: {err}"));
                    }
                    last_failure = err;
                    break;
                }
                if let Err(err) = run_cargo_xtask(guard, &["test"]) {
                    return Err(format!("Stage 2 local `cargo xtask test` failed: {err}"));
                }
                return Ok((SelectedTarget::Grandparent(candidate), reparented_head));
            }
        }
    }

    if bisect_parent_prefix {
        return bisect_unmerged_parent_prefix(
            guard,
            ctx,
            fork_point,
            !fork_point_tried,
            &last_failure,
        );
    }

    Err(last_failure)
}

fn bisect_unmerged_parent_prefix(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    ctx: &ReplayContext<'_>,
    fork_point: &FullGitSha,
    include_fork_point: bool,
    prior_failure: &str,
) -> Result<(SelectedTarget, FullGitSha), String> {
    let range = format!("{fork_point}..{}", ctx.parent_head);
    let parent_commits = parse_commit_sha_lines(&run_checked(
        guard.runner(),
        "git",
        &["rev-list", "--reverse", &range],
        ctx.repo_root,
    )?)?;
    let mut candidates: Vec<SelectedTarget> = Vec::with_capacity(parent_commits.len() + 1);
    if include_fork_point {
        candidates
            .push(SelectedTarget::Grandparent(GrandparentTarget::ForkPoint(fork_point.clone())));
    }
    candidates.extend(parent_commits.into_iter().map(SelectedTarget::ParentPrefix));
    if candidates.is_empty() {
        return Err(format!(
            "{prior_failure}. No unmerged parent commits available in `{range}` to bisect"
        ));
    }

    let mut window = BisectWindow::new(candidates.len());
    while let Some(mid) = window.next_mid() {
        let outcome = if try_stage1_replay(guard, ctx, candidates[mid].sha())?.is_some()
            && matches!(run_cargo_xtask_check(guard)?, LocalCheckOutcome::Passed)
        {
            BisectProbeOutcome::Passed
        } else {
            BisectProbeOutcome::Failed
        };
        window = window.step(outcome);
    }

    let Some(best_idx) = window.best() else {
        return Err(format!(
            "{prior_failure}. `--bisect-parent-prefix` found no passing prefix in `{range}` (assumes monotonic pass/fail results)"
        ));
    };
    let best_target = candidates[best_idx].clone();

    let reparented_head = try_stage1_replay(guard, ctx, best_target.sha())?.ok_or_else(|| {
        format!("selected bisect target `{}` failed to replay cleanly", best_target.sha())
    })?;
    if let Err(err) = run_cargo_xtask(guard, &["test"]) {
        return Err(format!(
            "Stage 2 local `cargo xtask test` failed on bisected target `{}`: {err}",
            best_target.sha()
        ));
    }

    Ok((best_target, reparented_head))
}

#[expect(
    clippy::too_many_arguments,
    reason = "post-stage2 coordinator carries verified state into hosted CI, stage3 RTI, and collapse"
)]
fn finish_after_local_stage2(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    args: &TryReparentArgs,
    verified_mode: &VerifiedMode,
    parent: &GitBranchName,
    original_branch_head: &FullGitSha,
    dag_chart_bin: &str,
    selected_target: SelectedTarget,
    reparented_head: FullGitSha,
    commit_count: usize,
    repo_root: &Path,
) -> Result<TryReparentOutcome, String> {
    let stage = match verified_mode {
        VerifiedMode::Local => {
            let (target_kind, target_sha) = selected_target.into_parts();
            OutcomeStage::Local { target_kind, target_sha }
        }
        VerifiedMode::PushWhatIf(verified) => {
            let (target_kind, target_sha) = selected_target.into_parts();
            let what_if_ref = WhatIfRef::for_branch(&args.branch);
            let what_if_ci = run_stage2_push_what_if_ci(
                guard.runner(),
                repo_root,
                verified,
                &args.grandparent,
                &what_if_ref,
                &reparented_head,
            )?;
            OutcomeStage::WhatIf { target_kind, target_sha, what_if_ref, what_if_ci }
        }
        VerifiedMode::Collapse { remote: verified, task_edge } => {
            let plan =
                CollapsePlan::try_new(selected_target, task_edge.clone(), &args.branch, parent)?;
            let what_if_ref = WhatIfRef::for_branch(&args.branch);
            let hosted_passed = verify_stage2_collapse_ci(
                guard.runner(),
                repo_root,
                verified,
                &args.grandparent,
                &what_if_ref,
                &reparented_head,
                HostedCheckPhase::BeforeRti,
            )?;
            let (rti_commits_verified, cleanup_warning) = run_collapse_mutations(
                guard,
                args,
                verified,
                &plan,
                &hosted_passed,
                original_branch_head,
                commit_count,
                dag_chart_bin,
                &reparented_head,
                &what_if_ref,
                repo_root,
            )?;
            OutcomeStage::Collapsed { plan, what_if_ref, rti_commits_verified, cleanup_warning }
        }
    };

    Ok(TryReparentOutcome {
        branch: args.branch.clone(),
        parent: parent.clone(),
        grandparent: args.grandparent.clone(),
        remote: args.remote.clone(),
        reparented_head,
        commit_count,
        stage,
    })
}

/// Classified Stage 3 / promotion failure routed through [`decide_probe_disposition`].
enum CollapseFailure {
    CandidateRejected(String),
    BranchMoved(String),
    Infrastructure(String),
}

impl CollapseFailure {
    const fn kind(&self) -> CollapseFailureKind {
        match self {
            Self::CandidateRejected(_) => CollapseFailureKind::CandidateRejected,
            Self::BranchMoved(_) => CollapseFailureKind::BranchMoved,
            Self::Infrastructure(_) => CollapseFailureKind::Infrastructure,
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::CandidateRejected(msg) | Self::BranchMoved(msg) | Self::Infrastructure(msg) => {
                msg
            }
        }
    }
}

fn handle_collapse_failure(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    temp_ref: &WhatIfRef,
    reparented_head: &FullGitSha,
    failure: CollapseFailure,
) -> String {
    let disposition = decide_probe_disposition(failure.kind());
    let msg = failure.into_message();
    match disposition {
        ProbeDisposition::DeleteWithLease => {
            match delete_remote_temp_ref(runner, repo_root, verified, temp_ref, reparented_head) {
                Ok(()) => msg,
                Err(cleanup_err) => format!("{msg} (cleanup warning: {cleanup_err})"),
            }
        }
        ProbeDisposition::PreserveProbe => msg,
    }
}

/// Proof token witnessing that Stage 2 hosted what-if CI passed for `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostedChecksPassed {
    head: FullGitSha,
}

/// Validated nonempty commit range `target..head` required before running Stage 3 RTI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RtiCandidateRange {
    head: FullGitSha,
    commits: Vec<FullGitSha>,
    verified_count: NonZeroUsize,
}

impl RtiCandidateRange {
    pub(crate) fn try_new(
        target: &FullGitSha,
        head: FullGitSha,
        commits: Vec<FullGitSha>,
        expected_commit_count: usize,
    ) -> Result<Self, String> {
        let Some(verified_count) = NonZeroUsize::new(commits.len()) else {
            return Err(format!(
                "Stage 3 `git rev-list` returned zero commits for `{target}..{head}`"
            ));
        };
        if commits.len() != expected_commit_count {
            return Err(format!(
                "Stage 3 `git rev-list` returned {} commit(s) for `{target}..{head}`, expected {expected_commit_count}",
                commits.len()
            ));
        }
        let unique: BTreeSet<&str> = commits.iter().map(FullGitSha::as_str).collect();
        if unique.len() != commits.len() {
            return Err(format!(
                "Stage 3 candidate range `{target}..{head}` contains duplicate commit SHAs"
            ));
        }
        if commits.iter().any(|sha| sha == target) {
            return Err(format!(
                "Stage 3 candidate range `{target}..{head}` unexpectedly includes target commit `{target}`"
            ));
        }
        if commits.last() != Some(&head) {
            return Err(format!(
                "Stage 3 candidate range `{target}..{head}` terminal commit does not match candidate head `{head}`"
            ));
        }
        Ok(Self { head, commits, verified_count })
    }

    pub(crate) fn commits(&self) -> &[FullGitSha] {
        &self.commits
    }

    pub(crate) const fn head(&self) -> &FullGitSha {
        &self.head
    }

    pub(crate) const fn verified_count(&self) -> NonZeroUsize {
        self.verified_count
    }
}

/// Proof token witnessing that Stage 3 per-commit RTI verified every commit in `target..head`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RtiVerifiedRange {
    range: RtiCandidateRange,
}

impl RtiVerifiedRange {
    const fn from_verified(range: RtiCandidateRange) -> Self {
        Self { range }
    }

    const fn head(&self) -> &FullGitSha {
        self.range.head()
    }

    const fn verified_count(&self) -> NonZeroUsize {
        self.range.verified_count()
    }
}

/// Joint proof token binding Stage 3 per-commit RTI and post-RTI Stage 2 hosted CI
/// onto the exact candidate SHA permitted to pass to `promote_branch_cas`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PromotableCandidate {
    head: FullGitSha,
    verified_count: NonZeroUsize,
}

impl PromotableCandidate {
    const fn head(&self) -> &FullGitSha {
        &self.head
    }

    const fn verified_count(&self) -> usize {
        self.verified_count.get()
    }
}

fn verify_stage2_collapse_after_rti(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    grandparent: &GitBranchName,
    temp_ref: &WhatIfRef,
    rti: &RtiVerifiedRange,
) -> Result<PromotableCandidate, String> {
    let refreshed_hosted = verify_stage2_collapse_ci(
        runner,
        repo_root,
        verified,
        grandparent,
        temp_ref,
        rti.head(),
        HostedCheckPhase::AfterRti,
    )?;
    Ok(PromotableCandidate { head: refreshed_hosted.head, verified_count: rti.verified_count() })
}

#[expect(
    clippy::too_many_arguments,
    reason = "collapse coordinator needs verified remote, plan, proof tokens, candidate, probe ref, and original head for rollback"
)]
fn run_collapse_mutations(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    args: &TryReparentArgs,
    verified: &VerifiedGitHubRemote,
    plan: &CollapsePlan,
    _initial_hosted_passed: &HostedChecksPassed,
    original_branch_head: &FullGitSha,
    expected_commit_count: usize,
    dag_chart_bin: &str,
    reparented_head: &FullGitSha,
    temp_ref: &WhatIfRef,
    repo_root: &Path,
) -> Result<(usize, Option<String>), String> {
    let rti_verified = match run_stage3_per_commit_rti(
        guard,
        plan.target_sha(),
        reparented_head,
        expected_commit_count,
    ) {
        Ok(verified_range) => verified_range,
        Err(failure) => {
            return Err(handle_collapse_failure(
                guard.runner(),
                repo_root,
                verified,
                temp_ref,
                reparented_head,
                failure,
            ));
        }
    };
    let promotable = verify_stage2_collapse_after_rti(
        guard.runner(),
        repo_root,
        verified,
        &args.grandparent,
        temp_ref,
        &rti_verified,
    )?;
    let preflight = verify_collapse_local_guards(
        guard.runner(),
        repo_root,
        &args.branch,
        plan.task_edge().is_some(),
        dag_chart_bin,
    )?;
    if let Err(failure) =
        promote_branch_cas(guard.runner(), repo_root, original_branch_head, &preflight, &promotable)
    {
        return Err(handle_collapse_failure(
            guard.runner(),
            repo_root,
            verified,
            temp_ref,
            promotable.head(),
            failure,
        ));
    }
    if let Some(edge) = plan.task_edge() {
        let post_result = verify_clean_working_tree(guard.runner(), repo_root)
            .map_err(|err| {
                let snap = read_plan_snapshot(&repo_root.join("plan.yaml"));
                let plan_outcome = classify_plan_edit_outcome(&snap, &snap, edge);
                (err, plan_outcome)
            })
            .and_then(|clean| {
                remove_plan_dependency(guard.runner(), repo_root, dag_chart_bin, edge, &clean)
            });
        if let Err((err, plan_outcome)) = post_result {
            return Err(rollback_promoted_branch_cas(
                guard.runner(),
                repo_root,
                &args.branch,
                original_branch_head,
                promotable.head(),
                &err,
                plan_outcome,
            ));
        }
    }
    let cleanup_warning =
        delete_remote_temp_ref(guard.runner(), repo_root, verified, temp_ref, promotable.head())
            .err();
    Ok((promotable.verified_count(), cleanup_warning))
}

fn query_what_if_ci_verdict(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    grandparent: &GitBranchName,
    reparented_head: &FullGitSha,
) -> Result<(WhatIfVerdictKind, String), String> {
    let repo_nwo = verified.repo_nwo();
    let required_checks = read_required_checks(runner, repo_root, repo_nwo, grandparent)?;

    let wd_endpoint = format!(
        "repos/{repo_nwo}/actions/workflows/ci.yml/runs?head_sha={reparented_head}&event=workflow_dispatch&per_page=100"
    );
    let wd_json = run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_endpoint],
        repo_root,
    )?;
    let latest_attempt = LatestDispatchAttempt::parse(&wd_json, reparented_head)?;
    let checks_endpoint =
        format!("repos/{repo_nwo}/commits/{reparented_head}/check-runs?per_page=100");
    let check_runs_json = run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--hostname", "github.com", &checks_endpoint],
        repo_root,
    )?;
    let complete_runs = CompleteCheckRuns::parse(&check_runs_json, reparented_head)?;
    let verdict =
        evaluate_complete_what_if_check_runs(&complete_runs, &required_checks, &latest_attempt);
    Ok(match verdict {
        WhatIfCheckVerdict::Empty => (WhatIfVerdictKind::Empty, String::new()),
        WhatIfCheckVerdict::Pending(items) => (WhatIfVerdictKind::Pending, items.join(", ")),
        WhatIfCheckVerdict::Passed => (WhatIfVerdictKind::Passed, String::new()),
        WhatIfCheckVerdict::Failed(reason) => (WhatIfVerdictKind::Failed, reason),
    })
}

fn run_stage2_push_what_if_ci(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    grandparent: &GitBranchName,
    temp_ref: &WhatIfRef,
    reparented_head: &FullGitSha,
) -> Result<WhatIfCiState, String> {
    let (verdict_kind, _detail) =
        query_what_if_ci_verdict(runner, repo_root, verified, grandparent, reparented_head)?;
    match decide_push_what_if_action(verdict_kind) {
        PushAction::AcceptPassed => Ok(WhatIfCiState::Passed),
        PushAction::PreservePending => Ok(WhatIfCiState::Pending),
        PushAction::DispatchWorkflow => {
            dispatch_what_if_workflow(runner, repo_root, verified, temp_ref, reparented_head)?;
            Ok(WhatIfCiState::Dispatched)
        }
    }
}

/// Phase at which collapse verifies Stage 2 hosted CI so failure wording stays accurate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostedCheckPhase {
    BeforeRti,
    AfterRti,
}

fn verify_stage2_collapse_ci(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    grandparent: &GitBranchName,
    temp_ref: &WhatIfRef,
    reparented_head: &FullGitSha,
    phase: HostedCheckPhase,
) -> Result<HostedChecksPassed, String> {
    let (verdict_kind, detail) =
        query_what_if_ci_verdict(runner, repo_root, verified, grandparent, reparented_head)?;
    match decide_collapse_action(verdict_kind) {
        CollapseAction::AcceptPassed => Ok(HostedChecksPassed { head: reparented_head.clone() }),
        CollapseAction::WaitOnPending => Err(format!(
            "Stage 2 hosted what-if CI is still pending on `{reparented_head}` ({detail}). Preserving remote probe ref `{temp_ref}` for retry once green"
        )),
        CollapseAction::DeleteProbeAndFail => {
            let action_label = match phase {
                HostedCheckPhase::BeforeRti => "skipped Stage 3 RTI",
                HostedCheckPhase::AfterRti => "aborted promotion after Stage 3 RTI",
            };
            let cleanup_note = match delete_remote_temp_ref(
                runner,
                repo_root,
                verified,
                temp_ref,
                reparented_head,
            ) {
                Ok(()) => format!("{action_label} and cleaned up `{temp_ref}`"),
                Err(cleanup_err) => {
                    format!("{action_label}, cleanup warning: {cleanup_err}")
                }
            };
            Err(format!(
                "Stage 2 hosted what-if CI failed on `{reparented_head}`: {detail} ({cleanup_note})"
            ))
        }
        CollapseAction::RequirePriorDispatch => Err(format!(
            "Stage 2 hosted what-if CI has not passed yet on `{reparented_head}`. Run with `--push-what-if` first and wait for green checks before `--collapse` (remote probe ref `{temp_ref}` preserved if present)"
        )),
    }
}

/// Lease-guarded publication request binding a probe push to its pre-observed remote OID.
struct ProbePublishRequest<'a> {
    verified: &'a VerifiedGitHubRemote,
    what_if_ref: &'a WhatIfRef,
    candidate_sha: &'a FullGitSha,
    expected_remote_oid: Option<FullGitSha>,
}

impl ProbePublishRequest<'_> {
    fn lease_arg(&self) -> String {
        match &self.expected_remote_oid {
            Some(oid) => self.what_if_ref.lease_arg(oid),
            None => format!("--force-with-lease={}:", self.what_if_ref.full_ref()),
        }
    }

    fn execute(&self, runner: &mut impl CommandRunner, repo_root: &Path) -> Result<(), String> {
        let lease = self.lease_arg();
        let push_refspec = self.what_if_ref.push_refspec(self.candidate_sha);
        drop(self.verified.run_git_checked(
            runner,
            repo_root,
            &["push", &lease, VERIFIED_REMOTE_SLOT, &push_refspec],
        )?);
        Ok(())
    }
}

pub(crate) fn parse_observed_probe_oid(
    raw_ls_remote: &str,
    expected_full_ref: &str,
) -> Result<Option<FullGitSha>, String> {
    let lines: Vec<&str> = raw_ls_remote.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return Ok(None);
    }
    if lines.len() != 1 {
        return Err(format!(
            "unexpected multi-line `git ls-remote` output for `{expected_full_ref}`"
        ));
    }
    let Some((raw_oid, raw_ref)) = lines[0].split_once('\t') else {
        return Err(format!(
            "malformed `git ls-remote` record `{}` for `{expected_full_ref}`",
            lines[0]
        ));
    };
    if raw_ref.trim() != expected_full_ref {
        return Err(format!(
            "unexpected `git ls-remote` ref `{}` while probing `{expected_full_ref}`",
            raw_ref.trim()
        ));
    }
    let oid = FullGitSha::try_new(raw_oid.trim().to_ascii_lowercase()).map_err(|err| {
        format!(
            "invalid OID `{}` from `git ls-remote` for `{expected_full_ref}`: {err}",
            raw_oid.trim()
        )
    })?;
    Ok(Some(oid))
}

fn observe_remote_probe_oid(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    temp_ref: &WhatIfRef,
) -> Result<Option<FullGitSha>, String> {
    let full_ref = temp_ref.full_ref();
    let stdout = verified.run_git_checked(
        runner,
        repo_root,
        &["ls-remote", "--heads", VERIFIED_REMOTE_SLOT, &full_ref],
    )?;
    parse_observed_probe_oid(&stdout, &full_ref)
}

fn dispatch_what_if_workflow(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    temp_ref: &WhatIfRef,
    reparented_head: &FullGitSha,
) -> Result<(), String> {
    let expected_remote_oid = observe_remote_probe_oid(runner, repo_root, verified, temp_ref)?;
    let publish = ProbePublishRequest {
        verified,
        what_if_ref: temp_ref,
        candidate_sha: reparented_head,
        expected_remote_oid,
    };
    publish.execute(runner, repo_root)?;
    let repo_arg = verified.gh_repo_arg();
    drop(run_checked(
        runner,
        "gh",
        &["workflow", "run", "ci.yml", "--repo", &repo_arg, "--ref", temp_ref.as_str()],
        repo_root,
    )?);
    Ok(())
}

fn run_stage3_per_commit_rti(
    guard: &mut ArmedWorktreeGuard<'_, impl CommandRunner>,
    target_sha: &FullGitSha,
    reparented_head: &FullGitSha,
    expected_commit_count: usize,
) -> Result<RtiVerifiedRange, CollapseFailure> {
    let range = format!("{target_sha}..{reparented_head}");
    let wt = guard.worktree_dir();
    let rev_list_out = run_checked(guard.runner(), "git", &["rev-list", "--reverse", &range], wt)
        .map_err(CollapseFailure::Infrastructure)?;
    let commits = parse_commit_sha_lines(&rev_list_out).map_err(CollapseFailure::Infrastructure)?;
    let validated_range = RtiCandidateRange::try_new(
        target_sha,
        reparented_head.clone(),
        commits,
        expected_commit_count,
    )
    .map_err(CollapseFailure::Infrastructure)?;
    let target_dir = guard.target_dir().to_string_lossy().into_owned();
    for commit in validated_range.commits() {
        drop(
            run_checked(guard.runner(), "git", &["checkout", "--detach", commit.as_str()], wt)
                .map_err(CollapseFailure::Infrastructure)?,
        );
        let out = guard
            .runner()
            .run_with_env(
                "cargo",
                &["xtask", "rti", commit.as_str()],
                wt,
                &[("CARGO_TARGET_DIR", target_dir.as_str())],
            )
            .map_err(|err| {
                CollapseFailure::Infrastructure(format!(
                    "failed to spawn `cargo xtask rti` on reparented commit `{commit}`: {err}"
                ))
            })?;
        match classify_gate_exit(out.status_code) {
            GateExit::Passed => {}
            GateExit::Rejected => {
                return Err(CollapseFailure::CandidateRejected(format!(
                    "Stage 3 per-commit `cargo xtask rti` failed on reparented commit `{commit}`: {}",
                    out.stderr.trim()
                )));
            }
            GateExit::Infrastructure => {
                return Err(CollapseFailure::Infrastructure(format!(
                    "Stage 3 per-commit `cargo xtask rti` hit an infrastructure error on reparented commit `{commit}` (status {:?}): {}",
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        }
    }
    Ok(RtiVerifiedRange::from_verified(validated_range))
}

struct CleanWorkingTree(());

/// Proof-carrying non-symbolic local branch ref (`refs/heads/<branch>`).
struct DirectBranchRef(String);

impl DirectBranchRef {
    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Proof-carrying token confirming local collapse preconditions were verified.
///
/// Intentionally omits [`CleanWorkingTree`] so post-promotion `plan.yaml` mutation must
/// obtain a fresh cleanliness proof after `git update-ref --no-deref`.
struct CollapsePreflight {
    direct_ref: DirectBranchRef,
}

impl CollapsePreflight {
    const fn direct_ref(&self) -> &DirectBranchRef {
        &self.direct_ref
    }
}

fn verify_collapse_local_guards(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    branch: &GitBranchName,
    mutates_plan_yaml: bool,
    dag_chart_bin: &str,
) -> Result<CollapsePreflight, String> {
    let direct_ref = verify_not_symbolic_branch_ref(runner, repo_root, branch)?;
    verify_branch_not_checked_out(runner, repo_root, branch)?;
    if mutates_plan_yaml {
        let _clean = verify_clean_working_tree(runner, repo_root)?;
        verify_dag_chart_available(runner, repo_root, dag_chart_bin)?;
    }
    Ok(CollapsePreflight { direct_ref })
}

fn verify_not_symbolic_branch_ref(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    branch: &GitBranchName,
) -> Result<DirectBranchRef, String> {
    let full_ref = QualifiedGitRef::local_head(branch);
    let out = runner.run("git", &["symbolic-ref", "--quiet", full_ref.as_str()], repo_root)?;
    if out.success() {
        return Err(format!(
            "refusing to promote branch `{branch}` because `{}` is a symbolic ref",
            full_ref.as_str()
        ));
    }
    if out.status_code == Some(1) && !has_non_hint_stderr(&out.stderr) {
        return Ok(DirectBranchRef(full_ref.0));
    }
    Err(format!(
        "failed to verify symbolic-ref status for `{}`: {}",
        full_ref.as_str(),
        out.stderr.trim()
    ))
}

fn verify_branch_not_checked_out(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    branch: &GitBranchName,
) -> Result<(), String> {
    let wt_list = run_checked(runner, "git", &["worktree", "list", "--porcelain"], repo_root)?;
    if let Some(conflict_path) = find_active_worktree_for_branch(&wt_list, branch)? {
        return Err(format!(
            "refusing to promote branch `{branch}` because it is checked out, rebasing, or bisecting in active worktree `{conflict_path}`"
        ));
    }
    Ok(())
}

fn verify_dag_chart_available(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    dag_chart_bin: &str,
) -> Result<(), String> {
    drop(run_checked(runner, dag_chart_bin, &["--version"], repo_root)?);
    Ok(())
}

fn verify_clean_working_tree(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
) -> Result<CleanWorkingTree, String> {
    let status = run_checked(
        runner,
        "git",
        &["status", "--porcelain", "--untracked-files=normal"],
        repo_root,
    )?;
    if !status.trim().is_empty() {
        return Err(format!(
            "refusing to mutate `plan.yaml` because checkout `{}` has a dirty working tree. Commit or stash local changes before running `--collapse` with `--task` and `--dep`",
            repo_root.display()
        ));
    }
    Ok(CleanWorkingTree(()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeHead<'a> {
    Branch(&'a str),
    Detached,
    Bare,
}

struct WorktreeBlockBuilder<'a> {
    path: &'a str,
    head: Option<WorktreeHead<'a>>,
    prunable: bool,
}

struct WorktreeBlock<'a> {
    path: &'a str,
    head: WorktreeHead<'a>,
    prunable: bool,
}

impl<'a> WorktreeBlockBuilder<'a> {
    fn set_head(&mut self, head: WorktreeHead<'a>, line_kind: &str) -> Result<(), String> {
        if self.head.is_some() {
            return Err(format!(
                "malformed `git worktree list --porcelain`: duplicate or conflicting `{line_kind}` head line for `{}`",
                self.path
            ));
        }
        self.head = Some(head);
        Ok(())
    }

    fn finish(self) -> Result<WorktreeBlock<'a>, String> {
        let head = self.head.ok_or_else(|| {
            format!(
                "malformed `git worktree list --porcelain`: worktree `{}` is missing a `branch`, `detached`, or `bare` head line",
                self.path
            )
        })?;
        Ok(WorktreeBlock { path: self.path, head, prunable: self.prunable })
    }
}

/// Proof-carrying set of branch refs currently owned by an in-progress Git
/// operation (`rebase-merge/head-name`, `rebase-apply/head-name`,
/// `rebase-merge/update-refs`, and `BISECT_START`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OperationOwnedRefs {
    refs: BTreeSet<String>,
}

impl OperationOwnedRefs {
    fn contains(&self, target_ref: &str) -> bool {
        self.refs.contains(target_ref)
    }
}

pub(crate) fn parse_bisect_start(raw: &str, label: &str) -> Result<BTreeSet<String>, String> {
    let mut lines = raw.lines();
    let Some(first) = lines.next() else {
        return Err(format!("malformed `{label}`: empty bisect start record"));
    };
    if lines.next().is_some() {
        return Err(format!("malformed `{label}`: expected a single bisect start line"));
    }
    let trimmed = first.trim();
    if trimmed.is_empty() {
        return Err(format!("malformed `{label}`: empty bisect start record"));
    }
    let mut refs = BTreeSet::new();
    if trimmed == "HEAD" {
        return Ok(refs);
    }
    let branch = GitBranchName::try_new(trimmed.to_owned())
        .map_err(|err| format!("malformed `{label}`: invalid branch `{trimmed}`: {err}"))?;
    refs.insert(format!("refs/heads/{branch}"));
    if trimmed.starts_with("refs/") {
        refs.insert(branch.as_str().to_owned());
    }
    Ok(refs)
}

pub(crate) fn parse_rebase_head_name(raw: &str, label: &str) -> Result<Option<String>, String> {
    let mut lines = raw.lines();
    let Some(first) = lines.next() else {
        return Err(format!("malformed `{label}`: empty head-name record"));
    };
    if lines.next().is_some() {
        return Err(format!("malformed `{label}`: expected a single head-name line"));
    }
    let trimmed = first.trim();
    if trimmed == "detached HEAD" {
        return Ok(None);
    }
    if trimmed.starts_with("refs/") {
        return Ok(Some(trimmed.to_owned()));
    }
    Err(format!("malformed `{label}`: unexpected head-name `{trimmed}`"))
}

pub(crate) fn parse_rebase_update_refs(raw: &str, label: &str) -> Result<BTreeSet<String>, String> {
    let lines: Vec<&str> = raw.lines().collect();
    let (chunks, remainder) = lines.as_chunks::<3>();
    if !remainder.is_empty() {
        return Err(format!(
            "malformed `{label}`: expected 3-line ref records, found {} line(s)",
            lines.len()
        ));
    }
    let mut refs = BTreeSet::new();
    for &[raw_ref, raw_before, raw_after] in chunks {
        let ref_name = raw_ref.trim();
        if !ref_name.starts_with("refs/") {
            return Err(format!("malformed `{label}`: invalid update-ref `{ref_name}`"));
        }
        FullGitSha::try_new(raw_before.trim().to_owned()).map_err(|err| {
            format!("malformed `{label}`: invalid before OID for `{ref_name}`: {err}")
        })?;
        FullGitSha::try_new(raw_after.trim().to_owned()).map_err(|err| {
            format!("malformed `{label}`: invalid after OID for `{ref_name}`: {err}")
        })?;
        refs.insert(ref_name.to_owned());
    }
    Ok(refs)
}

fn resolve_worktree_git_dir(wt_path: &Path) -> Result<PathBuf, String> {
    let dot_git = wt_path.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    let raw = fs::read_to_string(&dot_git).map_err(|err| {
        format!("failed to read `{}` for active worktree operation check: {err}", dot_git.display())
    })?;
    let dir_part = raw
        .trim()
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("malformed `.git` pointer in `{}`", dot_git.display()))?;
    let path = Path::new(dir_part);
    if path.is_absolute() { Ok(path.to_path_buf()) } else { Ok(wt_path.join(path)) }
}

fn read_operation_owned_refs(git_dir: &Path) -> Result<OperationOwnedRefs, String> {
    let mut refs = BTreeSet::new();
    for rel in ["rebase-merge/head-name", "rebase-apply/head-name"] {
        let head_path = git_dir.join(rel);
        if head_path.exists() {
            let content = fs::read_to_string(&head_path)
                .map_err(|err| format!("failed to read `{}`: {err}", head_path.display()))?;
            if let Some(head_ref) = parse_rebase_head_name(&content, rel)? {
                refs.insert(head_ref);
            }
        }
    }
    let update_refs_path = git_dir.join("rebase-merge/update-refs");
    if update_refs_path.exists() {
        let content = fs::read_to_string(&update_refs_path)
            .map_err(|err| format!("failed to read `{}`: {err}", update_refs_path.display()))?;
        refs.extend(parse_rebase_update_refs(&content, "rebase-merge/update-refs")?);
    }
    let bisect_start_path = git_dir.join("BISECT_START");
    if bisect_start_path.exists() {
        let content = fs::read_to_string(&bisect_start_path)
            .map_err(|err| format!("failed to read `{}`: {err}", bisect_start_path.display()))?;
        refs.extend(parse_bisect_start(&content, "BISECT_START")?);
    }
    Ok(OperationOwnedRefs { refs })
}

fn check_worktree_block(
    block: &WorktreeBlock<'_>,
    target_ref: &str,
) -> Result<Option<String>, String> {
    match block.head {
        WorktreeHead::Bare => Ok(None),
        WorktreeHead::Branch(branch_ref) if branch_ref == target_ref => {
            Ok(Some(block.path.to_owned()))
        }
        WorktreeHead::Branch(_) | WorktreeHead::Detached => {
            if block.prunable {
                return Ok(None);
            }
            let git_dir = resolve_worktree_git_dir(Path::new(block.path))?;
            let owned = read_operation_owned_refs(&git_dir)?;
            if owned.contains(target_ref) {
                return Ok(Some(block.path.to_owned()));
            }
            Ok(None)
        }
    }
}

fn find_active_worktree_for_branch(
    porcelain: &str,
    branch: &GitBranchName,
) -> Result<Option<String>, String> {
    let target_ref = format!("refs/heads/{branch}");
    let mut current: Option<WorktreeBlockBuilder<'_>> = None;
    let mut saw_worktree = false;
    for line in porcelain.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(builder) = current.take() {
                let block = builder.finish()?;
                if let Some(conflict) = check_worktree_block(&block, &target_ref)? {
                    return Ok(Some(conflict));
                }
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if current.is_some() {
                return Err(
                    "malformed `git worktree list --porcelain`: missing blank separator before `worktree`"
                        .to_owned(),
                );
            }
            let path_trimmed = path.trim();
            if path_trimmed.is_empty() {
                return Err(
                    "malformed `git worktree list --porcelain`: empty worktree path".to_owned()
                );
            }
            current =
                Some(WorktreeBlockBuilder { path: path_trimmed, head: None, prunable: false });
            saw_worktree = true;
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            let Some(block) = current.as_mut() else {
                return Err(
                    "malformed `git worktree list --porcelain`: `branch` line before `worktree`"
                        .to_owned(),
                );
            };
            let branch_trimmed = branch_ref.trim();
            if !branch_trimmed.starts_with("refs/") {
                return Err(format!(
                    "malformed `git worktree list --porcelain`: invalid branch ref `{branch_trimmed}`"
                ));
            }
            block.set_head(WorktreeHead::Branch(branch_trimmed), "branch")?;
        } else if trimmed == "detached" {
            let Some(block) = current.as_mut() else {
                return Err(
                    "malformed `git worktree list --porcelain`: `detached` line before `worktree`"
                        .to_owned(),
                );
            };
            block.set_head(WorktreeHead::Detached, "detached")?;
        } else if trimmed == "bare" {
            let Some(block) = current.as_mut() else {
                return Err(
                    "malformed `git worktree list --porcelain`: `bare` line before `worktree`"
                        .to_owned(),
                );
            };
            block.set_head(WorktreeHead::Bare, "bare")?;
        } else if trimmed == "prunable" || line.starts_with("prunable ") {
            let Some(block) = current.as_mut() else {
                return Err(
                    "malformed `git worktree list --porcelain`: `prunable` line before `worktree`"
                        .to_owned(),
                );
            };
            block.prunable = true;
        }
    }
    if let Some(builder) = current {
        let block = builder.finish()?;
        if let Some(conflict) = check_worktree_block(&block, &target_ref)? {
            return Ok(Some(conflict));
        }
    }
    if !saw_worktree {
        return Err("`git worktree list --porcelain` returned zero worktrees".to_owned());
    }
    Ok(None)
}

/// Observed semantic state of `plan.yaml` after a post-promotion dependency step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanEditOutcome {
    /// Verified that `plan.yaml` parses validly and still retains the target edge.
    Retained,
    /// Verified that `plan.yaml` validly transitioned from containing the edge to omitting it.
    Applied,
    /// Could not verify either clean removal or retained presence of the target edge.
    Unverified,
}

fn read_plan_snapshot(path: &Path) -> Result<Option<Vec<u8>>, io::ErrorKind> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.kind()),
    }
}

fn parse_normalized_plan_id(raw: &str, kind: &str) -> Result<TaskId, String> {
    let trimmed = raw.trim_ascii();
    TaskId::try_new(trimmed.to_owned())
        .map_err(|err| format!("invalid {kind} `{raw}` in plan.yaml: {err}"))
}

pub(crate) fn count_plan_yaml_edge_matches(bytes: &[u8], edge: &TaskEdge) -> Result<usize, String> {
    let text = std::str::from_utf8(bytes).map_err(|err| format!("non-UTF-8 plan.yaml: {err}"))?;
    let docs =
        YamlLoader::load_from_str(text).map_err(|err| format!("invalid plan.yaml: {err}"))?;
    let [Yaml::Hash(root)] = docs.as_slice() else {
        return Err("plan.yaml must contain a single YAML mapping".to_owned());
    };
    let Some(Yaml::Array(tasks)) = root.get(&Yaml::String("tasks".to_owned())) else {
        return Err("plan.yaml is missing a `tasks` sequence".to_owned());
    };
    let mut found_matches: Option<usize> = None;
    for entry in tasks {
        let Yaml::Hash(map) = entry else {
            return Err("plan.yaml `tasks` entry must be a mapping".to_owned());
        };
        let Some(Yaml::String(raw_id)) = map.get(&Yaml::String("id".to_owned())) else {
            return Err("plan.yaml task entry is missing string `id`".to_owned());
        };
        let task_id = parse_normalized_plan_id(raw_id, "task id")?;
        if task_id == *edge.task_id() {
            if found_matches.is_some() {
                return Err(format!("duplicate task `{task_id}` in plan.yaml"));
            }
            let match_count = match map.get(&Yaml::String("depends_on".to_owned())) {
                None => 0,
                Some(Yaml::Array(deps)) => {
                    let mut count = 0usize;
                    for dep in deps {
                        let Yaml::String(raw_dep) = dep else {
                            return Err(format!(
                                "non-string dependency under `{task_id}` in plan.yaml"
                            ));
                        };
                        let dep_id = parse_normalized_plan_id(raw_dep, "dependency id")?;
                        if dep_id == *edge.dep_id() {
                            count += 1;
                        }
                    }
                    count
                }
                Some(_) => {
                    return Err(format!(
                        "invalid `depends_on` field under `{task_id}` in plan.yaml"
                    ));
                }
            };
            found_matches = Some(match_count);
        }
    }
    found_matches.ok_or_else(|| format!("task `{}` not found in plan.yaml", edge.task_id()))
}

pub(crate) fn classify_plan_edit_outcome(
    before: &Result<Option<Vec<u8>>, io::ErrorKind>,
    after: &Result<Option<Vec<u8>>, io::ErrorKind>,
    edge: &TaskEdge,
) -> PlanEditOutcome {
    match (before, after) {
        (Ok(Some(b)), Ok(Some(a))) if b == a => {
            if count_plan_yaml_edge_matches(b, edge) == Ok(1) {
                PlanEditOutcome::Retained
            } else {
                PlanEditOutcome::Unverified
            }
        }
        (Ok(Some(b)), Ok(Some(a)))
            if count_plan_yaml_edge_matches(b, edge) == Ok(1)
                && count_plan_yaml_edge_matches(a, edge) == Ok(0) =>
        {
            PlanEditOutcome::Applied
        }
        _ => PlanEditOutcome::Unverified,
    }
}

/// Closed outcome of attempting reverse-CAS branch rollback after a post-promotion failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BranchRollbackOutcome {
    Restored,
    NotRestored,
}

/// Truthful recovery summary rendered from the closed product `(BranchRollbackOutcome, PlanEditOutcome)`.
#[must_use]
pub(crate) const fn rollback_state_summary(
    branch_outcome: BranchRollbackOutcome,
    plan_outcome: PlanEditOutcome,
) -> &'static str {
    match (branch_outcome, plan_outcome) {
        (BranchRollbackOutcome::Restored, PlanEditOutcome::Retained) => {
            "leaving the original branch and dependency intact"
        }
        (BranchRollbackOutcome::Restored, PlanEditOutcome::Applied) => {
            "however `plan.yaml` changed before failure. Inspect `plan.yaml` to reconcile the dependency"
        }
        (BranchRollbackOutcome::Restored, PlanEditOutcome::Unverified) => {
            "however `plan.yaml` state could not be verified. Inspect `plan.yaml` before retrying"
        }
        (BranchRollbackOutcome::NotRestored, PlanEditOutcome::Retained) => {
            "branch rollback did not complete and the current branch tip is unconfirmed while `plan.yaml` still retains the dependency. Reconcile manually"
        }
        (BranchRollbackOutcome::NotRestored, PlanEditOutcome::Applied) => {
            "branch rollback did not complete and the current branch tip is unconfirmed while `plan.yaml` changed. Reconcile both manually"
        }
        (BranchRollbackOutcome::NotRestored, PlanEditOutcome::Unverified) => {
            "branch rollback did not complete and both the current branch tip and `plan.yaml` state are unconfirmed. Reconcile both manually"
        }
    }
}

fn promote_branch_cas(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    original_branch_head: &FullGitSha,
    preflight: &CollapsePreflight,
    candidate: &PromotableCandidate,
) -> Result<(), CollapseFailure> {
    let out = runner
        .run(
            "git",
            &[
                "update-ref",
                "--no-deref",
                preflight.direct_ref().as_str(),
                candidate.head().as_str(),
                original_branch_head.as_str(),
            ],
            repo_root,
        )
        .map_err(|err| {
            CollapseFailure::Infrastructure(format!(
                "failed to spawn `git update-ref` for `{}`: {err}",
                preflight.direct_ref().as_str()
            ))
        })?;
    if !out.success() {
        return Err(CollapseFailure::BranchMoved(format!(
            "failed to promote `{}` from `{original_branch_head}` to `{}`: {}",
            preflight.direct_ref().as_str(),
            candidate.head(),
            out.stderr.trim()
        )));
    }
    Ok(())
}

fn rollback_promoted_branch_cas(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    branch: &GitBranchName,
    original_branch_head: &FullGitSha,
    reparented_head: &FullGitSha,
    cause: &str,
    plan_outcome: PlanEditOutcome,
) -> String {
    let direct_ref = match verify_not_symbolic_branch_ref(runner, repo_root, branch).and_then(
        |direct| verify_branch_not_checked_out(runner, repo_root, branch).map(|()| direct),
    ) {
        Ok(direct) => direct,
        Err(guard_err) => {
            let suffix = rollback_state_summary(BranchRollbackOutcome::NotRestored, plan_outcome);
            return format!(
                "{cause}. Refused to roll back `refs/heads/{branch}` from `{reparented_head}` to `{original_branch_head}`: {guard_err} ({suffix})"
            );
        }
    };
    match run_checked(
        runner,
        "git",
        &[
            "update-ref",
            "--no-deref",
            direct_ref.as_str(),
            original_branch_head.as_str(),
            reparented_head.as_str(),
        ],
        repo_root,
    ) {
        Ok(_) => {
            let suffix = rollback_state_summary(BranchRollbackOutcome::Restored, plan_outcome);
            format!(
                "{cause}. Rolled back `{}` to `{original_branch_head}` ({suffix})",
                direct_ref.as_str()
            )
        }
        Err(rollback_err) => {
            let suffix = rollback_state_summary(BranchRollbackOutcome::NotRestored, plan_outcome);
            format!(
                "{cause}. Failed to roll back `{}` from `{reparented_head}` to `{original_branch_head}`: {rollback_err} ({suffix})",
                direct_ref.as_str()
            )
        }
    }
}

fn remove_plan_dependency(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    dag_chart_bin: &str,
    edge: &TaskEdge,
    _clean: &CleanWorkingTree,
) -> Result<(), (String, PlanEditOutcome)> {
    let plan_path = repo_root.join("plan.yaml");
    let before = read_plan_snapshot(&plan_path);
    match &before {
        Ok(Some(bytes)) => match count_plan_yaml_edge_matches(bytes, edge) {
            Ok(1) => {}
            Ok(0) => {
                return Err((
                    format!(
                        "refusing to invoke `{dag_chart_bin}` because `{}` does not contain edge `{} -> {}`",
                        plan_path.display(),
                        edge.task_id(),
                        edge.dep_id()
                    ),
                    PlanEditOutcome::Unverified,
                ));
            }
            Ok(count) => {
                return Err((
                    format!(
                        "refusing to invoke `{dag_chart_bin}` because `{}` contains {count} ambiguous matching entries for edge `{} -> {}`",
                        plan_path.display(),
                        edge.task_id(),
                        edge.dep_id()
                    ),
                    PlanEditOutcome::Unverified,
                ));
            }
            Err(err) => {
                return Err((
                    format!(
                        "refusing to invoke `{dag_chart_bin}` because `{}` could not be validated: {err}",
                        plan_path.display()
                    ),
                    PlanEditOutcome::Unverified,
                ));
            }
        },
        Ok(None) => {
            return Err((
                format!(
                    "refusing to invoke `{dag_chart_bin}` because `{}` does not exist",
                    plan_path.display()
                ),
                PlanEditOutcome::Unverified,
            ));
        }
        Err(kind) => {
            return Err((
                format!(
                    "refusing to invoke `{dag_chart_bin}` because `{}` could not be read ({kind:?})",
                    plan_path.display()
                ),
                PlanEditOutcome::Unverified,
            ));
        }
    }
    let args = edge.dependency_remove_args();
    let cmd_res = run_checked(runner, dag_chart_bin, &args, repo_root);
    let after = read_plan_snapshot(&plan_path);
    let outcome = classify_plan_edit_outcome(&before, &after, edge);
    match (cmd_res, outcome) {
        (Ok(_), PlanEditOutcome::Applied) => Ok(()),
        (Ok(_), PlanEditOutcome::Retained) => Err((
            format!(
                "`{dag_chart_bin}` exited 0 without removing `{} -> {}` from `{}`",
                edge.task_id(),
                edge.dep_id(),
                plan_path.display()
            ),
            PlanEditOutcome::Retained,
        )),
        (Ok(_), PlanEditOutcome::Unverified) => Err((
            format!(
                "`{dag_chart_bin}` exited 0 but `{}` could not be verified after removing `{} -> {}`",
                plan_path.display(),
                edge.task_id(),
                edge.dep_id()
            ),
            PlanEditOutcome::Unverified,
        )),
        (Err(err), _) => Err((err, outcome)),
    }
}

fn delete_remote_temp_ref(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    verified: &VerifiedGitHubRemote,
    temp_ref: &WhatIfRef,
    expected_sha: &FullGitSha,
) -> Result<(), String> {
    let lease = temp_ref.lease_arg(expected_sha);
    let delete_refspec = temp_ref.delete_refspec();
    drop(
        verified
            .run_git_checked(
                runner,
                repo_root,
                &["push", &lease, VERIFIED_REMOTE_SLOT, &delete_refspec],
            )
            .map_err(|err| format!("failed to delete remote probe ref `{temp_ref}`: {err}"))?,
    );
    Ok(())
}

fn remove_temp_worktree(runner: &mut impl CommandRunner, repo_root: &Path, worktree_dir: &Path) {
    let wt_str = worktree_dir.to_string_lossy();
    drop(runner.run("git", &["worktree", "remove", "--force", &wt_str], repo_root));
}

/// Render a human-readable summary of a completed `try-reparent` run.
#[must_use]
pub(crate) fn format_outcome(outcome: &TryReparentOutcome) -> String {
    let target_label = |kind: ReparentTargetKind| match kind {
        ReparentTargetKind::ParentPrefix => outcome.parent.as_str(),
        ReparentTargetKind::GrandparentHead | ReparentTargetKind::ForkPoint => {
            outcome.grandparent.as_str()
        }
    };
    match &outcome.stage {
        OutcomeStage::Local { target_kind, .. } => format!(
            "try-reparent: verified `{}` onto `{}` ({}) at `{}` ({} commit(s), what-if CI: {})\n",
            outcome.branch,
            target_label(*target_kind),
            target_kind.as_str(),
            outcome.reparented_head,
            outcome.commit_count,
            WhatIfCiState::NotRequested.as_str(),
        ),
        OutcomeStage::WhatIf { target_kind, what_if_ci, .. } => format!(
            "try-reparent: verified `{}` onto `{}` ({}) at `{}` ({} commit(s), what-if CI: {})\n",
            outcome.branch,
            target_label(*target_kind),
            target_kind.as_str(),
            outcome.reparented_head,
            outcome.commit_count,
            what_if_ci.as_str(),
        ),
        OutcomeStage::Collapsed { plan, rti_commits_verified, cleanup_warning, .. } => {
            let kind = plan.target_kind();
            let dep_note = match plan.task_edge() {
                Some(edge) => {
                    format!(" and removed plan.yaml edge `{} -> {}`", edge.task_id(), edge.dep_id())
                }
                None => String::new(),
            };
            let warn_note = match cleanup_warning {
                Some(warn) => format!(" (cleanup warning: {warn})"),
                None => String::new(),
            };
            format!(
                "try-reparent: collapsed `{}` onto `{}` ({}) at `{}` ({} commit(s) RTI-verified){dep_note}{warn_note}\n",
                outcome.branch,
                target_label(kind),
                kind.as_str(),
                outcome.reparented_head,
                rti_commits_verified,
            )
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/try_reparent.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/try_reparent.rs"]
mod proptests;
