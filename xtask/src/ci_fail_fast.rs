//! Fail-fast CI cancellation for `cargo xtask ci-fail-fast`.
//!
//! On CI failure for commit SHA `S` inside workflow run `R`:
//! 1. Layer 3 runs first under an explicit aggregate wall-clock deadline
//!    (`LAYER3_AGGREGATE_BUDGET_MS = 120_000`) with each Layer 3 `gh` invocation
//!    clamped to `min(FAIL_FAST_HELPER_TIMEOUT_MS, remaining_layer3_ms)`:
//!    sweeps all 6 active workflow run
//!    statuses in forward lifecycle order (`requested`, `pending`, `waiting`,
//!    `action_required`, `queued`, `in_progress`) plus a `[queued, in_progress]`
//!    reconciliation pass before invoking compare or cancel calls, counts
//!    distinct workflow run IDs to detect `total_count` truncation explicitly,
//!    and cancels every other active workflow run of the same workflow whose
//!    head SHA has `S` as an ancestor (`ahead` or `identical` via GitHub
//!    Compare API), failing closed on unknown ancestry or API errors so
//!    unrelated PRs are never cancelled and stopping early on budget exhaustion
//!    so Layer 2 always runs with guaranteed remaining budget.
//! 2. Layer 2 runs last so cancelling workflow run `R` never terminates the
//!    watcher before Layer 3 completes: paginates sibling jobs in run `R` with
//!    distinct job ID `total_count` verification, excludes dedicated
//!    `FailFastHelperCheck` watcher jobs from the active gate-job count, treats
//!    unrecognized non-helper job statuses fail-safe as active, and cancels run
//!    `R` when any non-helper gate job remains active (or when the jobs probe
//!    is unavailable or truncated), skipping self-cancellation only when every
//!    reported job was observed and zero non-helper gate jobs remain active.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU64;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::Deserialize;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

use crate::domain::{
    FAIL_FAST_HELPER_TIMEOUT_MS, FailFastHelperCheck, FullGitSha, GateKind,
    LAYER3_AGGREGATE_BUDGET_MS, RepoSlug,
};
use crate::merge_pr::{CommandRunner, SystemCommandRunner, run_checked, run_checked_with_timeout};

const DEFAULT_WORKFLOW: &str = "ci.yml";

const USAGE_HINT: &str = "usage: cargo xtask ci-fail-fast --run-id <ID> --sha <SHA> [--repo <OWNER/REPO>] [--workflow <FILE>] [--dry-run]";

/// Closed list of active GitHub Actions workflow run statuses queried in
/// forward lifecycle order during Layer 3 collection.
pub(crate) const ACTIVE_WORKFLOW_RUN_STATUSES: [WorkflowRunStatus; 6] = [
    WorkflowRunStatus::Requested,
    WorkflowRunStatus::Pending,
    WorkflowRunStatus::Waiting,
    WorkflowRunStatus::ActionRequired,
    WorkflowRunStatus::Queued,
    WorkflowRunStatus::InProgress,
];

/// Fast reconciliation pass re-querying terminal active execution statuses
/// after the forward lifecycle sweep to catch late transitions.
pub(crate) const RECONCILIATION_WORKFLOW_RUN_STATUSES: [WorkflowRunStatus; 2] =
    [WorkflowRunStatus::Queued, WorkflowRunStatus::InProgress];

/// Bounded GitHub Actions workflow run identifier (`>= 1`) for
/// `cargo xtask ci-fail-fast`.
///
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<WorkflowRunId>` carries zero size overhead.
#[verin::domain(1..=18_446_744_073_709_551_615)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkflowRunId(NonZeroU64);

const _: () = assert!(std::mem::size_of::<Option<WorkflowRunId>>() == std::mem::size_of::<u64>());

/// Typed error returned when a workflow filename violates safe REST path-segment rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidWorkflowFileNameError;

impl fmt::Display for InvalidWorkflowFileNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid workflow filename")
    }
}

impl std::error::Error for InvalidWorkflowFileNameError {}

/// Pure `verin` predicate enforcing safe single-segment workflow filenames
/// (no leading `-`, no leading or trailing `.`, and no `..` traversal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValidWorkflowFileName;

impl verin::Predicate<str> for ValidWorkflowFileName {
    type Error = InvalidWorkflowFileNameError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.starts_with('-')
            || value.starts_with('.')
            || value.ends_with('.')
            || value.contains("..")
        {
            Err(InvalidWorkflowFileNameError)
        } else {
            Ok(())
        }
    }
}

/// Validated GitHub Actions workflow filename or numeric workflow ID for
/// `cargo xtask ci-fail-fast --workflow <FILE>` (`1..=128` safe ASCII bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.'),
    predicate(ValidWorkflowFileName),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkflowFileName(String);

/// Closed set of GitHub Actions workflow run and job lifecycle statuses.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkflowRunStatus {
    /// Run or job is queued waiting for a runner.
    #[verin(wire = "queued")]
    Queued,
    /// Run or job is actively executing.
    #[verin(wire = "in_progress")]
    InProgress,
    /// Run or job is waiting for an environment or concurrency gate.
    #[verin(wire = "waiting")]
    Waiting,
    /// Run or job is pending scheduling.
    #[verin(wire = "pending")]
    Pending,
    /// Run or job was requested and has not finished.
    #[verin(wire = "requested")]
    Requested,
    /// Run or job is paused awaiting action.
    #[verin(wire = "action_required")]
    ActionRequired,
    /// Run or job has finished executing.
    #[verin(wire = "completed")]
    Completed,
    /// Run or job ended in cancelled state.
    #[verin(wire = "cancelled")]
    Cancelled,
    /// Run or job ended in failure state.
    #[verin(wire = "failure")]
    Failure,
    /// Run or job ended in neutral state.
    #[verin(wire = "neutral")]
    Neutral,
    /// Run or job ended in skipped state.
    #[verin(wire = "skipped")]
    Skipped,
    /// Run or job ended in stale state.
    #[verin(wire = "stale")]
    Stale,
    /// Run or job ended in success state.
    #[verin(wire = "success")]
    Success,
    /// Run or job ended in timed-out state.
    #[verin(wire = "timed_out")]
    TimedOut,
}

/// Closed set of GitHub Compare API `/repos/{owner}/{repo}/compare/{base}...{head}` statuses.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompareStatus {
    /// Candidate head is strictly ahead of the failed commit (`base` is an ancestor of `head`).
    #[verin(wire = "ahead")]
    Ahead,
    /// Candidate head equals the failed commit (`base` is an ancestor of `head`).
    #[verin(wire = "identical")]
    Identical,
    /// Candidate head is behind the failed commit (`base` is not an ancestor of `head`).
    #[verin(wire = "behind")]
    Behind,
    /// Candidate head diverged from the failed commit (`base` is not an ancestor of `head`).
    #[verin(wire = "diverged")]
    Diverged,
}

verin::verus! {
    impl WorkflowRunId {
        /// Return the underlying workflow run ID (`>= 1`).
        #[inline]
        #[must_use]
        pub(crate) const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                out >= 1,
        {
            self.as_inner().get()
        }

        /// Construct a [`WorkflowRunId`] from a raw non-zero `u64`.
        #[inline]
        #[must_use]
        pub(crate) fn from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (raw >= 1) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl WorkflowRunStatus {
        /// Specification predicate: `true` when this run or job status is still active and cancellable.
        pub open spec fn spec_is_active(self) -> bool {
            matches!(
                self,
                WorkflowRunStatus::Queued
                    | WorkflowRunStatus::InProgress
                    | WorkflowRunStatus::Waiting
                    | WorkflowRunStatus::Pending
                    | WorkflowRunStatus::Requested
                    | WorkflowRunStatus::ActionRequired
            )
        }

        /// Return `true` when this workflow run or job is still active and cancellable.
        #[inline]
        #[must_use]
        pub(crate) const fn is_active(self) -> (out: bool)
            ensures
                out == self.spec_is_active(),
        {
            matches!(
                self,
                Self::Queued
                    | Self::InProgress
                    | Self::Waiting
                    | Self::Pending
                    | Self::Requested
                    | Self::ActionRequired
            )
        }
    }

    /// Prove that [`WorkflowRunStatus::spec_is_active`] partitions all 14 statuses
    /// cleanly into the 6 active lifecycle states and 8 terminal states.
    pub proof fn lemma_workflow_run_status_active_partition(status: WorkflowRunStatus)
        ensures
            status.spec_is_active()
                <==> !matches!(
                    status,
                    WorkflowRunStatus::Completed
                        | WorkflowRunStatus::Cancelled
                        | WorkflowRunStatus::Failure
                        | WorkflowRunStatus::Neutral
                        | WorkflowRunStatus::Skipped
                        | WorkflowRunStatus::Stale
                        | WorkflowRunStatus::Success
                        | WorkflowRunStatus::TimedOut
                ),
    {
    }

    impl CompareStatus {
        /// Specification predicate: `true` when `base` is an ancestor of `head` (`ahead` or `identical`).
        pub open spec fn spec_base_is_ancestor(self) -> bool {
            matches!(self, CompareStatus::Ahead | CompareStatus::Identical)
        }

        /// Return `true` when `base` is an ancestor of `head` (`ahead` or `identical`).
        #[inline]
        #[must_use]
        pub(crate) const fn base_is_ancestor(self) -> (out: bool)
            ensures
                out == self.spec_base_is_ancestor(),
        {
            matches!(self, Self::Ahead | Self::Identical)
        }
    }

    /// Prove that [`CompareStatus::spec_base_is_ancestor`] holds if and only if
    /// the compare status is neither `behind` nor `diverged`.
    pub proof fn lemma_compare_status_ancestry_partition(status: CompareStatus)
        ensures
            status.spec_base_is_ancestor()
                <==> !matches!(status, CompareStatus::Behind | CompareStatus::Diverged),
    {
    }

    /// Ancestry verification evidence obtained for a candidate workflow run head commit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AncestryEvidence {
        /// Verified GitHub Compare API relationship (`failed_sha...candidate_head_sha`).
        Known(CompareStatus),
        /// Ancestry could not be verified (API error, missing commit, or unknown status).
        Unknown,
    }

    /// Fail-closed cancellation decision for a candidate workflow run in `ci-fail-fast`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DependentRunDecision {
        /// Cancel the active dependent workflow run whose head has the failed commit as an ancestor.
        Cancel,
        /// Skip the failing run itself (handled separately by sibling job cancellation).
        SkipSelfRun,
        /// Skip an already-completed, terminal, or unrecognized-status run.
        SkipInactive,
        /// Skip an active run on an unrelated commit (`behind` or `diverged`).
        SkipUnrelated,
        /// Skip an active run whose ancestry could not be verified (fail closed).
        SkipUnknownAncestry,
    }

    /// Specification predicate: `true` when `ci-fail-fast` must check commit ancestry
    /// for a candidate workflow run.
    pub open spec fn spec_needs_ancestry_check(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
    ) -> bool {
        !is_self_run && match status {
            Some(s) => s.spec_is_active(),
            None => false,
        }
    }

    /// Return `true` when a candidate workflow run is a different active run
    /// requiring ancestry verification before cancellation.
    #[inline]
    #[must_use]
    pub(crate) const fn needs_ancestry_check(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
    ) -> (out: bool)
        ensures
            out == spec_needs_ancestry_check(is_self_run, status),
            is_self_run ==> !out,
    {
        if is_self_run {
            false
        } else {
            match status {
                Some(s) => s.is_active(),
                None => false,
            }
        }
    }

    /// Specification predicate: `true` when ancestry evidence proves `failed_sha` is an ancestor.
    pub open spec fn spec_ancestry_is_ancestor(ancestry: AncestryEvidence) -> bool {
        match ancestry {
            AncestryEvidence::Known(cmp) => cmp.spec_base_is_ancestor(),
            AncestryEvidence::Unknown => false,
        }
    }

    /// Specification decision for whether a candidate workflow run must be cancelled
    /// as a dependent build of the failed commit.
    pub open spec fn spec_decide_dependent_run(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
        ancestry: AncestryEvidence,
    ) -> DependentRunDecision {
        if is_self_run {
            DependentRunDecision::SkipSelfRun
        } else {
            match status {
                Some(s) if s.spec_is_active() => match ancestry {
                    AncestryEvidence::Known(cmp) if cmp.spec_base_is_ancestor() => {
                        DependentRunDecision::Cancel
                    }
                    AncestryEvidence::Known(_) => DependentRunDecision::SkipUnrelated,
                    AncestryEvidence::Unknown => DependentRunDecision::SkipUnknownAncestry,
                },
                _ => DependentRunDecision::SkipInactive,
            }
        }
    }

    /// Decide whether a candidate workflow run should be cancelled as a dependent build.
    #[inline]
    #[must_use]
    pub(crate) const fn decide_dependent_run(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
        ancestry: AncestryEvidence,
    ) -> (out: DependentRunDecision)
        ensures
            out == spec_decide_dependent_run(is_self_run, status, ancestry),
            (out == DependentRunDecision::Cancel)
                <==> (spec_needs_ancestry_check(is_self_run, status)
                    && spec_ancestry_is_ancestor(ancestry)),
            is_self_run ==> (out == DependentRunDecision::SkipSelfRun),
            (ancestry == AncestryEvidence::Unknown) ==> (out != DependentRunDecision::Cancel),
    {
        if is_self_run {
            DependentRunDecision::SkipSelfRun
        } else {
            match status {
                Some(s) if s.is_active() => match ancestry {
                    AncestryEvidence::Known(cmp) if cmp.base_is_ancestor() => {
                        DependentRunDecision::Cancel
                    }
                    AncestryEvidence::Known(_) => DependentRunDecision::SkipUnrelated,
                    AncestryEvidence::Unknown => DependentRunDecision::SkipUnknownAncestry,
                },
                _ => DependentRunDecision::SkipInactive,
            }
        }
    }

    /// Prove that dependent cancellation happens if and only if the candidate is a
    /// different active run whose head commit has the failed commit as an ancestor.
    pub proof fn lemma_dependent_cancel_requires_active_other_run_with_verified_ancestry(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
        ancestry: AncestryEvidence,
    )
        ensures
            (spec_decide_dependent_run(is_self_run, status, ancestry)
                == DependentRunDecision::Cancel)
                <==> (spec_needs_ancestry_check(is_self_run, status)
                    && spec_ancestry_is_ancestor(ancestry)),
    {
    }

    /// Prove that unknown ancestry (such as API errors or missing commits) never
    /// cancels a candidate run.
    pub proof fn lemma_unknown_ancestry_never_cancels(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
    )
        ensures
            spec_decide_dependent_run(is_self_run, status, AncestryEvidence::Unknown)
                != DependentRunDecision::Cancel,
    {
    }

    /// Prove that the failing workflow run itself is never classified as a
    /// dependent cancellation target.
    pub proof fn lemma_self_run_never_cancelled_as_dependent(
        status: Option<WorkflowRunStatus>,
        ancestry: AncestryEvidence,
    )
        ensures
            spec_decide_dependent_run(true, status, ancestry)
                == DependentRunDecision::SkipSelfRun,
    {
    }

    /// Prove that `behind` and `diverged` candidate commits are never cancelled.
    pub proof fn lemma_behind_or_diverged_never_cancelled(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
        cmp: CompareStatus,
    )
        requires
            matches!(cmp, CompareStatus::Behind | CompareStatus::Diverged),
        ensures
            spec_decide_dependent_run(is_self_run, status, AncestryEvidence::Known(cmp))
                != DependentRunDecision::Cancel,
    {
    }

    /// Prove that completed, terminal, or unrecognized-status runs are never cancelled.
    pub proof fn lemma_inactive_or_unknown_status_never_cancelled(
        is_self_run: bool,
        status: Option<WorkflowRunStatus>,
        ancestry: AncestryEvidence,
    )
        requires
            match status {
                Some(s) => !s.spec_is_active(),
                None => true,
            },
        ensures
            spec_decide_dependent_run(is_self_run, status, ancestry)
                != DependentRunDecision::Cancel,
    {
    }

    /// Result of probing sibling gate jobs in the currently failing workflow run.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SelfRunSiblingProbe {
        /// At least one non-helper gate job is still active (`active_gate_jobs >= 1`).
        ActiveSiblingsPresent,
        /// All reported jobs were observed and zero non-helper gate jobs remain active (`active_gate_jobs == 0`).
        NoActiveSiblings,
        /// The jobs API failed, returned zero pages, or was truncated (`observed < total_count`).
        ProbeUnavailable,
    }

    /// Decision for cancelling the currently failing workflow run to stop sibling gate jobs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SelfRunCancelDecision {
        /// Cancel the failing workflow run to stop active sibling gate jobs.
        CancelSelfRun,
        /// Skip self-cancellation because no non-helper sibling gate jobs remain active.
        SkipNoActiveSiblings,
    }

    /// Specification predicate: `true` when one workflow job counts as an active
    /// (or unrecognized-status fail-safe) non-helper sibling gate job.
    pub open spec fn spec_is_active_sibling_gate_job(
        is_fail_fast_helper: bool,
        status: Option<WorkflowRunStatus>,
    ) -> bool {
        !is_fail_fast_helper && match status {
            Some(s) => s.spec_is_active(),
            None => true,
        }
    }

    /// Return `true` when one workflow job is an active (or unrecognized-status
    /// fail-safe) non-helper gate job.
    #[inline]
    #[must_use]
    pub(crate) const fn is_active_sibling_gate_job(
        is_fail_fast_helper: bool,
        status: Option<WorkflowRunStatus>,
    ) -> (out: bool)
        ensures
            out == spec_is_active_sibling_gate_job(is_fail_fast_helper, status),
            is_fail_fast_helper ==> !out,
            (!is_fail_fast_helper && status is None) ==> out,
    {
        if is_fail_fast_helper {
            false
        } else {
            match status {
                Some(s) => s.is_active(),
                None => true,
            }
        }
    }

    /// Prove that dedicated fail-fast watcher helper jobs are never counted as
    /// active sibling gate jobs, preventing concurrent watchers from cancelling each other.
    pub proof fn lemma_fail_fast_helper_never_counted_as_active_sibling(
        status: Option<WorkflowRunStatus>,
    )
        ensures
            !spec_is_active_sibling_gate_job(true, status),
    {
    }

    /// Prove that an unrecognized job status on a non-helper sibling gate job
    /// always fails safe as active so Layer 2 cancels rather than falsely skipping.
    pub proof fn lemma_unknown_non_helper_job_status_fails_safe_active()
        ensures
            spec_is_active_sibling_gate_job(false, None),
    {
    }

    /// Classification of whether Layer 3 still has aggregate wall-clock budget remaining.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Layer3BudgetStatus {
        /// Elapsed milliseconds are strictly below the aggregate Layer 3 deadline.
        WithinBudget,
        /// Elapsed milliseconds reached or exceeded the aggregate Layer 3 deadline.
        Exhausted,
    }

    /// Specification classification for the Layer 3 aggregate wall-clock deadline.
    pub open spec fn spec_classify_layer3_budget(
        elapsed_ms: u64,
        budget_ms: u64,
    ) -> Layer3BudgetStatus {
        if elapsed_ms < budget_ms {
            Layer3BudgetStatus::WithinBudget
        } else {
            Layer3BudgetStatus::Exhausted
        }
    }

    /// Classify whether Layer 3 may start another GitHub API call before its
    /// aggregate wall-clock deadline expires.
    #[inline]
    #[must_use]
    pub(crate) const fn classify_layer3_budget(
        elapsed_ms: u64,
        budget_ms: u64,
    ) -> (out: Layer3BudgetStatus)
        ensures
            out == spec_classify_layer3_budget(elapsed_ms, budget_ms),
            (out == Layer3BudgetStatus::WithinBudget) <==> (elapsed_ms < budget_ms),
            (out == Layer3BudgetStatus::Exhausted) <==> (elapsed_ms >= budget_ms),
    {
        if elapsed_ms < budget_ms {
            Layer3BudgetStatus::WithinBudget
        } else {
            Layer3BudgetStatus::Exhausted
        }
    }

    /// Prove that once elapsed time reaches or exceeds the Layer 3 budget,
    /// Layer 3 stops immediately so Layer 2 always retains its reserved budget.
    pub proof fn lemma_layer3_budget_exhausted_stops_before_deadline_overflow(
        elapsed_ms: u64,
        budget_ms: u64,
    )
        requires
            elapsed_ms >= budget_ms,
        ensures
            spec_classify_layer3_budget(elapsed_ms, budget_ms)
                == Layer3BudgetStatus::Exhausted,
    {
    }

    /// Specification remaining per-call timeout in milliseconds for a Layer 3
    /// GitHub API call clamped to `min(max_call_timeout_ms, budget_ms - elapsed_ms)`.
    ///
    /// Returns `None` once `elapsed_ms >= budget_ms` or when
    /// `max_call_timeout_ms == 0`.
    pub open spec fn spec_clamped_layer3_call_timeout_ms(
        elapsed_ms: u64,
        budget_ms: u64,
        max_call_timeout_ms: u64,
    ) -> Option<u64> {
        if elapsed_ms >= budget_ms || max_call_timeout_ms == 0 {
            None
        } else {
            let remaining = (budget_ms - elapsed_ms) as u64;
            if remaining < max_call_timeout_ms {
                Some(remaining)
            } else {
                Some(max_call_timeout_ms)
            }
        }
    }

    /// Compute the bounded per-call timeout in milliseconds for one Layer 3
    /// GitHub API call, clamped to `min(max_call_timeout_ms, budget_ms - elapsed_ms)`.
    ///
    /// Returns `None` once the aggregate deadline is exhausted or when
    /// `max_call_timeout_ms == 0`, guaranteeing an in-flight call never runs
    /// past `budget_ms`.
    #[inline]
    #[must_use]
    pub(crate) const fn clamped_layer3_call_timeout_ms(
        elapsed_ms: u64,
        budget_ms: u64,
        max_call_timeout_ms: u64,
    ) -> (out: Option<u64>)
        ensures
            out == spec_clamped_layer3_call_timeout_ms(
                elapsed_ms,
                budget_ms,
                max_call_timeout_ms,
            ),
            (elapsed_ms >= budget_ms || max_call_timeout_ms == 0) <==> out is None,
            out matches Some(ms) ==> (
                ms >= 1
                    && ms <= max_call_timeout_ms
                    && (elapsed_ms as int) + (ms as int) <= (budget_ms as int)
            ),
    {
        match classify_layer3_budget(elapsed_ms, budget_ms) {
            Layer3BudgetStatus::Exhausted => None,
            Layer3BudgetStatus::WithinBudget => {
                if max_call_timeout_ms == 0 {
                    None
                } else {
                    let remaining = budget_ms - elapsed_ms;
                    if remaining < max_call_timeout_ms {
                        Some(remaining)
                    } else {
                        Some(max_call_timeout_ms)
                    }
                }
            }
        }
    }

    /// Prove that every permitted Layer 3 per-call timeout in milliseconds is
    /// positive, bounded by `max_call_timeout_ms`, and never extends past
    /// `budget_ms`.
    pub proof fn lemma_clamped_layer3_timeout_never_exceeds_budget(
        elapsed_ms: u64,
        budget_ms: u64,
        max_call_timeout_ms: u64,
    )
        ensures
            match spec_clamped_layer3_call_timeout_ms(
                elapsed_ms,
                budget_ms,
                max_call_timeout_ms,
            ) {
                Some(ms) => {
                    elapsed_ms < budget_ms
                        && ms >= 1
                        && ms <= max_call_timeout_ms
                        && (elapsed_ms as int) + (ms as int) <= (budget_ms as int)
                }
                None => elapsed_ms >= budget_ms || max_call_timeout_ms == 0,
            },
    {
    }

    /// Specification classification of active non-helper gate jobs, observed total
    /// jobs, and reported `total_count` in the failing workflow run.
    pub open spec fn spec_classify_self_run_siblings(
        active_gate_job_count: usize,
        observed_job_count: usize,
        reported_total_count: usize,
    ) -> SelfRunSiblingProbe {
        if active_gate_job_count >= 1 {
            SelfRunSiblingProbe::ActiveSiblingsPresent
        } else if observed_job_count < reported_total_count {
            SelfRunSiblingProbe::ProbeUnavailable
        } else {
            SelfRunSiblingProbe::NoActiveSiblings
        }
    }

    /// Classify whether the failing workflow run has any active non-helper sibling
    /// gate jobs, failing safe to [`SelfRunSiblingProbe::ProbeUnavailable`] on truncated listings.
    #[inline]
    #[must_use]
    pub(crate) const fn classify_self_run_siblings(
        active_gate_job_count: usize,
        observed_job_count: usize,
        reported_total_count: usize,
    ) -> (out: SelfRunSiblingProbe)
        ensures
            out == spec_classify_self_run_siblings(
                active_gate_job_count,
                observed_job_count,
                reported_total_count,
            ),
            (out == SelfRunSiblingProbe::ActiveSiblingsPresent) <==> (active_gate_job_count >= 1),
            (out == SelfRunSiblingProbe::ProbeUnavailable)
                <==> (active_gate_job_count == 0 && observed_job_count < reported_total_count),
            (out == SelfRunSiblingProbe::NoActiveSiblings)
                <==> (active_gate_job_count == 0 && observed_job_count >= reported_total_count),
    {
        if active_gate_job_count >= 1 {
            SelfRunSiblingProbe::ActiveSiblingsPresent
        } else if observed_job_count < reported_total_count {
            SelfRunSiblingProbe::ProbeUnavailable
        } else {
            SelfRunSiblingProbe::NoActiveSiblings
        }
    }

    /// Specification decision for whether to cancel the failing workflow run itself.
    pub open spec fn spec_decide_self_run_cancel(
        probe: SelfRunSiblingProbe,
    ) -> SelfRunCancelDecision {
        match probe {
            SelfRunSiblingProbe::NoActiveSiblings => SelfRunCancelDecision::SkipNoActiveSiblings,
            SelfRunSiblingProbe::ActiveSiblingsPresent
            | SelfRunSiblingProbe::ProbeUnavailable => SelfRunCancelDecision::CancelSelfRun,
        }
    }

    /// Decide whether to invoke `gh run cancel` on the failing workflow run itself.
    #[inline]
    #[must_use]
    pub(crate) const fn decide_self_run_cancel(
        probe: SelfRunSiblingProbe,
    ) -> (out: SelfRunCancelDecision)
        ensures
            out == spec_decide_self_run_cancel(probe),
            (out == SelfRunCancelDecision::SkipNoActiveSiblings)
                <==> (probe == SelfRunSiblingProbe::NoActiveSiblings),
    {
        match probe {
            SelfRunSiblingProbe::NoActiveSiblings => SelfRunCancelDecision::SkipNoActiveSiblings,
            SelfRunSiblingProbe::ActiveSiblingsPresent
            | SelfRunSiblingProbe::ProbeUnavailable => SelfRunCancelDecision::CancelSelfRun,
        }
    }

    /// Prove that self-cancellation is skipped if and only if no sibling gate jobs are active.
    pub proof fn lemma_no_active_siblings_skips_self_cancel(probe: SelfRunSiblingProbe)
        ensures
            (spec_decide_self_run_cancel(probe) == SelfRunCancelDecision::SkipNoActiveSiblings)
                <==> (probe == SelfRunSiblingProbe::NoActiveSiblings),
    {
    }

    /// Prove that active siblings or an unavailable jobs probe always cancel the failing run.
    pub proof fn lemma_active_siblings_or_probe_error_cancels_self(probe: SelfRunSiblingProbe)
        requires
            probe != SelfRunSiblingProbe::NoActiveSiblings,
        ensures
            spec_decide_self_run_cancel(probe) == SelfRunCancelDecision::CancelSelfRun,
    {
    }

    /// Prove that a truncated jobs response (`observed < reported_total`) never
    /// skips self-cancellation.
    pub proof fn lemma_truncated_jobs_probe_never_skips_self_cancel(
        active_gate_job_count: usize,
        observed_job_count: usize,
        reported_total_count: usize,
    )
        requires
            observed_job_count < reported_total_count,
        ensures
            spec_decide_self_run_cancel(spec_classify_self_run_siblings(
                active_gate_job_count,
                observed_job_count,
                reported_total_count,
            )) == SelfRunCancelDecision::CancelSelfRun,
    {
    }

    /// Completeness classification for a paginated GitHub workflow-runs listing.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WorkflowRunsListingCompleteness {
        /// Every reported workflow run was observed (`observed_runs >= reported_total`).
        Complete,
        /// Fewer workflow runs were observed than reported (`observed_runs < reported_total`).
        Truncated,
    }

    /// Specification predicate: `true` when every reported workflow run was observed.
    pub open spec fn spec_workflow_runs_listing_complete(
        observed_runs: usize,
        reported_total: usize,
    ) -> bool {
        observed_runs >= reported_total
    }

    /// Classify whether a paginated GitHub workflow-runs listing is complete or truncated.
    #[inline]
    #[must_use]
    pub(crate) const fn classify_workflow_runs_listing(
        observed_runs: usize,
        reported_total: usize,
    ) -> (out: WorkflowRunsListingCompleteness)
        ensures
            (out == WorkflowRunsListingCompleteness::Complete)
                <==> spec_workflow_runs_listing_complete(observed_runs, reported_total),
            (out == WorkflowRunsListingCompleteness::Truncated)
                <==> (observed_runs < reported_total),
    {
        if observed_runs < reported_total {
            WorkflowRunsListingCompleteness::Truncated
        } else {
            WorkflowRunsListingCompleteness::Complete
        }
    }

    /// Prove that observing fewer workflow runs than `total_count` is always detected
    /// as truncated so Layer 3 never silently drops active dependents.
    pub proof fn lemma_truncated_workflow_runs_listing_detected(
        observed_runs: usize,
        reported_total: usize,
    )
        requires
            observed_runs < reported_total,
        ensures
            !spec_workflow_runs_listing_complete(observed_runs, reported_total),
    {
    }

    /// Dedicated non-zero exit code when Layer 2 completed cleanly and only
    /// Layer 3 dependent cancellation recorded partial errors.
    pub const EXIT_PARTIAL_DEPENDENT_ERRORS: u8 = 2;

    /// Closed process exit classification for `cargo xtask ci-fail-fast`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CiFailFastExitDisposition {
        /// Both Layer 2 and Layer 3 finished with zero errors (exit code `0`).
        Clean,
        /// Layer 2 completed cleanly while Layer 3 recorded partial errors (exit code `2`).
        PartialDependentErrors,
        /// Layer 2 failed to cancel the self run (exit code `1`).
        Layer2Failed,
    }

    /// Specification predicate: `true` when live Layer 2 self-cancellation was
    /// required and failed.
    pub open spec fn spec_layer2_self_cancel_failed(
        self_run_decision: SelfRunCancelDecision,
        dry_run: bool,
        self_run_cancelled: bool,
    ) -> bool {
        matches!(self_run_decision, SelfRunCancelDecision::CancelSelfRun)
            && !dry_run
            && !self_run_cancelled
    }

    /// Return `true` when live Layer 2 self-cancellation was required and failed.
    #[inline]
    #[must_use]
    pub(crate) const fn layer2_self_cancel_failed(
        self_run_decision: SelfRunCancelDecision,
        dry_run: bool,
        self_run_cancelled: bool,
    ) -> (out: bool)
        ensures
            out == spec_layer2_self_cancel_failed(self_run_decision, dry_run, self_run_cancelled),
            (self_run_decision == SelfRunCancelDecision::SkipNoActiveSiblings) ==> !out,
            dry_run ==> !out,
    {
        matches!(self_run_decision, SelfRunCancelDecision::CancelSelfRun)
            && !dry_run
            && !self_run_cancelled
    }

    /// Specification process exit classification from Layer 2 failure and total error flags.
    pub open spec fn spec_decide_exit_disposition(
        layer2_failed: bool,
        has_errors: bool,
    ) -> CiFailFastExitDisposition {
        if layer2_failed {
            CiFailFastExitDisposition::Layer2Failed
        } else if has_errors {
            CiFailFastExitDisposition::PartialDependentErrors
        } else {
            CiFailFastExitDisposition::Clean
        }
    }

    /// Classify the process exit disposition for `cargo xtask ci-fail-fast`.
    #[inline]
    #[must_use]
    pub(crate) const fn decide_exit_disposition(
        layer2_failed: bool,
        has_errors: bool,
    ) -> (out: CiFailFastExitDisposition)
        ensures
            out == spec_decide_exit_disposition(layer2_failed, has_errors),
            (out == CiFailFastExitDisposition::Clean) <==> (!layer2_failed && !has_errors),
            (out == CiFailFastExitDisposition::Layer2Failed) <==> layer2_failed,
            (out == CiFailFastExitDisposition::PartialDependentErrors)
                <==> (!layer2_failed && has_errors),
    {
        if layer2_failed {
            CiFailFastExitDisposition::Layer2Failed
        } else if has_errors {
            CiFailFastExitDisposition::PartialDependentErrors
        } else {
            CiFailFastExitDisposition::Clean
        }
    }

    /// Specification process exit code for each [`CiFailFastExitDisposition`].
    pub open spec fn spec_exit_code(disposition: CiFailFastExitDisposition) -> u8 {
        match disposition {
            CiFailFastExitDisposition::Clean => 0,
            CiFailFastExitDisposition::PartialDependentErrors => EXIT_PARTIAL_DEPENDENT_ERRORS,
            CiFailFastExitDisposition::Layer2Failed => 1,
        }
    }

    /// Return the process exit code for a [`CiFailFastExitDisposition`].
    #[inline]
    #[must_use]
    pub(crate) const fn exit_code_for_disposition(
        disposition: CiFailFastExitDisposition,
    ) -> (out: u8)
        ensures
            out == spec_exit_code(disposition),
            (out == 0) <==> (disposition == CiFailFastExitDisposition::Clean),
            (out == EXIT_PARTIAL_DEPENDENT_ERRORS)
                <==> (disposition == CiFailFastExitDisposition::PartialDependentErrors),
            (out == 1) <==> (disposition == CiFailFastExitDisposition::Layer2Failed),
    {
        match disposition {
            CiFailFastExitDisposition::Clean => 0,
            CiFailFastExitDisposition::PartialDependentErrors => EXIT_PARTIAL_DEPENDENT_ERRORS,
            CiFailFastExitDisposition::Layer2Failed => 1,
        }
    }

    /// Prove that a clean `SkipNoActiveSiblings` decision never produces exit code `1`
    /// so the CI watcher shell script never overrides it with `gh run cancel`.
    pub proof fn lemma_skip_no_active_siblings_never_triggers_layer2_fallback(
        dry_run: bool,
        self_run_cancelled: bool,
        has_errors: bool,
    )
        ensures
            spec_exit_code(spec_decide_exit_disposition(
                spec_layer2_self_cancel_failed(
                    SelfRunCancelDecision::SkipNoActiveSiblings,
                    dry_run,
                    self_run_cancelled,
                ),
                has_errors,
            )) != 1,
    {
    }

    /// Prove that a failed live self-cancellation always produces exit code `1`
    /// so the CI watcher shell script runs its `gh run cancel` fallback.
    pub proof fn lemma_failed_live_self_cancel_triggers_layer2_fallback(has_errors: bool)
        ensures
            spec_exit_code(spec_decide_exit_disposition(
                spec_layer2_self_cancel_failed(SelfRunCancelDecision::CancelSelfRun, false, false),
                has_errors,
            )) == 1,
    {
    }
}

/// Parsed CLI arguments for `cargo xtask ci-fail-fast`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CiFailFastArgs {
    pub(crate) run_id: WorkflowRunId,
    pub(crate) failed_sha: FullGitSha,
    pub(crate) repo: Option<RepoSlug>,
    pub(crate) workflow: WorkflowFileName,
    pub(crate) dry_run: bool,
}

/// Summary of a single workflow run entry parsed from GitHub's workflow runs API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedWorkflowRun {
    pub(crate) id: WorkflowRunId,
    pub(crate) head_sha: String,
    pub(crate) status: Option<WorkflowRunStatus>,
}

/// Aggregated workflow run listing parsed across all slurped pages of
/// `GET /repos/{owner}/{repo}/actions/workflows/{workflow}/runs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedWorkflowRuns {
    pub(crate) runs: Vec<ObservedWorkflowRun>,
    pub(crate) observed_runs: usize,
    pub(crate) reported_total: usize,
}

/// Aggregated workflow job counts parsed across all slurped pages of
/// `GET /repos/{owner}/{repo}/actions/runs/{run_id}/jobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObservedWorkflowJobs {
    pub(crate) active_gate_jobs: usize,
    pub(crate) observed_jobs: usize,
    pub(crate) reported_total: usize,
}

/// Verified outcome of a `cargo xtask ci-fail-fast` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CiFailFastOutcome {
    pub(crate) repo: RepoSlug,
    pub(crate) workflow: WorkflowFileName,
    pub(crate) run_id: WorkflowRunId,
    pub(crate) failed_sha: FullGitSha,
    pub(crate) dry_run: bool,
    pub(crate) cancelled_dependent_runs: Vec<WorkflowRunId>,
    pub(crate) skipped_self: usize,
    pub(crate) skipped_inactive: usize,
    pub(crate) skipped_unrelated: usize,
    pub(crate) skipped_unknown_ancestry: usize,
    pub(crate) self_run_decision: SelfRunCancelDecision,
    pub(crate) self_run_cancelled: bool,
    pub(crate) layer2_probe_failed: bool,
    pub(crate) layer3_error_count: usize,
    pub(crate) errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawWorkflowRunsResponse {
    total_count: usize,
    workflow_runs: Vec<RawWorkflowRun>,
}

#[derive(Debug, Deserialize)]
struct RawWorkflowRun {
    id: u64,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    status: String,
}

#[derive(Debug, Deserialize)]
struct RawCompareResponse {
    status: String,
}

#[derive(Debug, Deserialize)]
struct RawWorkflowJobsResponse {
    total_count: usize,
    jobs: Vec<RawWorkflowJob>,
}

#[derive(Debug, Deserialize)]
struct RawWorkflowJob {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
}

/// Format an accurate stderr diagnostic when Layer 2 disposition completed
/// cleanly (or dry-run evaluated Layer 2 without cancelling) while partial
/// errors were recorded.
#[must_use]
pub(crate) fn format_partial_error_diagnostic(outcome: &CiFailFastOutcome) -> String {
    let detail = outcome.errors.join("; ");
    let prefix = if outcome.dry_run {
        "xtask `ci-fail-fast` dry-run evaluated Layer 2 without cancelling"
    } else if outcome.layer2_probe_failed {
        "xtask `ci-fail-fast` completed Layer 2 self-cancel"
    } else {
        "xtask `ci-fail-fast` completed Layer 2"
    };
    match (outcome.layer2_probe_failed, outcome.layer3_error_count > 0) {
        (true, true) => format!("{prefix} with Layer 2 probe and Layer 3 errors: {detail}"),
        (true, false) => format!("{prefix} after Layer 2 jobs probe error: {detail}"),
        (false, _) => format!("{prefix} with Layer 3 errors: {detail}"),
    }
}

/// Entrypoint for `cargo xtask ci-fail-fast`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<ExitCode, String> {
    let mut runner = SystemCommandRunner::new(GateKind::FailFastHelper);
    run_and_print(repo_root, extra_args, &mut runner)
}

pub(crate) fn run_and_print(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut impl CommandRunner,
) -> Result<ExitCode, String> {
    let outcome = run_with_runner(repo_root, extra_args, runner)?;
    print!("{}", format_outcome(&outcome));
    let layer2_failed = layer2_self_cancel_failed(
        outcome.self_run_decision,
        outcome.dry_run,
        outcome.self_run_cancelled,
    );
    let disposition = decide_exit_disposition(layer2_failed, !outcome.errors.is_empty());
    let code = exit_code_for_disposition(disposition);
    match disposition {
        CiFailFastExitDisposition::Clean => Ok(ExitCode::from(code)),
        CiFailFastExitDisposition::PartialDependentErrors => {
            eprintln!("{}", format_partial_error_diagnostic(&outcome));
            Ok(ExitCode::from(code))
        }
        CiFailFastExitDisposition::Layer2Failed => Err(outcome.errors.join("; ")),
    }
}

/// Parse CLI arguments for `cargo xtask ci-fail-fast`.
pub(crate) fn parse_args(extra_args: &[String]) -> Result<CiFailFastArgs, String> {
    let mut run_id: Option<WorkflowRunId> = None;
    let mut failed_sha: Option<FullGitSha> = None;
    let mut repo: Option<RepoSlug> = None;
    let mut raw_workflow: Option<&str> = None;
    let mut dry_run = false;

    let mut idx = 0usize;
    while idx < extra_args.len() {
        let arg = extra_args[idx].as_str();
        if arg == "--dry-run" {
            dry_run = true;
            idx += 1;
        } else if arg == "--run-id" {
            let value = extra_args
                .get(idx + 1)
                .ok_or_else(|| format!("`--run-id` requires a run ID ({USAGE_HINT})"))?;
            set_run_id(&mut run_id, value)?;
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--run-id=") {
            set_run_id(&mut run_id, value)?;
            idx += 1;
        } else if arg == "--sha" {
            let value = extra_args.get(idx + 1).ok_or_else(|| {
                format!("`--sha` requires a 40-character commit SHA ({USAGE_HINT})")
            })?;
            set_failed_sha(&mut failed_sha, value)?;
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--sha=") {
            set_failed_sha(&mut failed_sha, value)?;
            idx += 1;
        } else if arg == "--repo" {
            let value = extra_args
                .get(idx + 1)
                .ok_or_else(|| format!("`--repo` requires an `owner/repo` slug ({USAGE_HINT})"))?;
            set_repo(&mut repo, value)?;
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--repo=") {
            set_repo(&mut repo, value)?;
            idx += 1;
        } else if arg == "--workflow" {
            let value = extra_args.get(idx + 1).ok_or_else(|| {
                format!("`--workflow` requires a workflow filename ({USAGE_HINT})")
            })?;
            set_raw_workflow(&mut raw_workflow, value)?;
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--workflow=") {
            set_raw_workflow(&mut raw_workflow, value)?;
            idx += 1;
        } else {
            return Err(format!("unknown `ci-fail-fast` argument `{arg}` ({USAGE_HINT})"));
        }
    }

    let run_id =
        run_id.ok_or_else(|| format!("missing required `--run-id <ID>` option ({USAGE_HINT})"))?;
    let failed_sha = failed_sha
        .ok_or_else(|| format!("missing required `--sha <SHA>` option ({USAGE_HINT})"))?;
    let workflow_name = raw_workflow.unwrap_or(DEFAULT_WORKFLOW);
    let workflow = WorkflowFileName::try_new(workflow_name.to_owned()).map_err(|err| {
        format!("invalid `--workflow` filename `{workflow_name}`: {err} ({USAGE_HINT})")
    })?;

    Ok(CiFailFastArgs { run_id, failed_sha, repo, workflow, dry_run })
}

fn set_run_id(slot: &mut Option<WorkflowRunId>, raw: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--run-id` option ({USAGE_HINT})"));
    }
    let parsed = raw
        .trim()
        .parse::<WorkflowRunId>()
        .map_err(|err| format!("invalid `--run-id` value `{raw}`: {err} ({USAGE_HINT})"))?;
    *slot = Some(parsed);
    Ok(())
}

fn set_failed_sha(slot: &mut Option<FullGitSha>, raw: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--sha` option ({USAGE_HINT})"));
    }
    let parsed = FullGitSha::try_new(raw.trim().to_ascii_lowercase())
        .map_err(|err| format!("invalid `--sha` commit `{raw}`: {err} ({USAGE_HINT})"))?;
    *slot = Some(parsed);
    Ok(())
}

fn parse_repo_slug(raw: &str) -> Result<RepoSlug, String> {
    RepoSlug::try_new(raw.to_owned())
        .map_err(|err| format!("invalid repository slug `{}`: {err}", raw.trim()))
}

fn set_repo(slot: &mut Option<RepoSlug>, raw: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--repo` option ({USAGE_HINT})"));
    }
    let parsed = parse_repo_slug(raw)?;
    *slot = Some(parsed);
    Ok(())
}

fn set_raw_workflow<'a>(slot: &mut Option<&'a str>, raw: &'a str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--workflow` option ({USAGE_HINT})"));
    }
    *slot = Some(raw);
    Ok(())
}

/// Normalize a raw GitHub workflow run or job status string into [`WorkflowRunStatus`].
#[must_use]
pub(crate) fn parse_workflow_run_status(raw: &str) -> Option<WorkflowRunStatus> {
    WorkflowRunStatus::parse(raw.trim().to_ascii_lowercase().as_str()).ok()
}

/// Parse slurped paginated workflow run pages from
/// `gh api --paginate --slurp repos/{owner}/{repo}/actions/workflows/{workflow}/runs?...`.
///
/// Deduplicates runs by [`WorkflowRunId`] across overlapping pages so
/// `observed_runs` reflects distinct run IDs before comparing against
/// `reported_total`.
pub(crate) fn parse_workflow_runs_pages(raw_json: &str) -> Result<ObservedWorkflowRuns, String> {
    let pages: Vec<RawWorkflowRunsResponse> = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse GitHub workflow runs JSON: {err}"))?;
    if pages.is_empty() {
        return Err("GitHub workflow runs JSON returned zero pages".to_owned());
    }
    let mut seen_ids: BTreeSet<WorkflowRunId> = BTreeSet::new();
    let mut runs = Vec::new();
    let mut reported_total = 0usize;
    for page in pages {
        reported_total = reported_total.max(page.total_count);
        for raw in page.workflow_runs {
            let id = WorkflowRunId::from_u64(raw.id).ok_or_else(|| {
                format!("invalid workflow run ID `{}` in GitHub workflow runs JSON", raw.id)
            })?;
            let status = parse_workflow_run_status(&raw.status);
            if seen_ids.insert(id) {
                runs.push(ObservedWorkflowRun { id, head_sha: raw.head_sha, status });
            }
        }
    }
    let observed_runs = seen_ids.len();
    Ok(ObservedWorkflowRuns { runs, observed_runs, reported_total })
}

/// Parse the compare status from `GET /repos/{owner}/{repo}/compare/{base}...{head}`.
pub(crate) fn parse_compare_status(raw_json: &str) -> Result<CompareStatus, String> {
    let response: RawCompareResponse = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse GitHub compare JSON: {err}"))?;
    CompareStatus::parse(response.status.trim().to_ascii_lowercase().as_str())
        .map_err(|err| format!("unsupported GitHub compare status `{}`: {err}", response.status))
}

/// Parse slurped paginated workflow jobs pages from
/// `gh api --paginate --slurp repos/{owner}/{repo}/actions/runs/{run_id}/jobs?per_page=100`.
///
/// Deduplicates jobs by required non-zero `id` across overlapping pages so
/// `observed_jobs` reflects distinct job IDs before comparing against
/// `reported_total`, and treats unrecognized non-helper statuses fail-safe as
/// active.
pub(crate) fn parse_workflow_jobs_pages(raw_json: &str) -> Result<ObservedWorkflowJobs, String> {
    let pages: Vec<RawWorkflowJobsResponse> = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse GitHub workflow jobs JSON: {err}"))?;
    if pages.is_empty() {
        return Err("GitHub workflow jobs JSON returned zero pages".to_owned());
    }
    let mut seen_jobs: BTreeMap<NonZeroU64, bool> = BTreeMap::new();
    let mut reported_total = 0usize;
    for page in pages {
        reported_total = reported_total.max(page.total_count);
        for job in page.jobs {
            let id = NonZeroU64::new(job.id).ok_or_else(|| {
                format!("invalid workflow job ID `{}` in GitHub workflow jobs JSON", job.id)
            })?;
            let is_helper = FailFastHelperCheck::parse(job.name.trim()).is_ok();
            let status = parse_workflow_run_status(&job.status);
            let is_active = is_active_sibling_gate_job(is_helper, status);
            let entry = seen_jobs.entry(id).or_insert(false);
            *entry |= is_active;
        }
    }
    let observed_jobs = seen_jobs.len();
    let active_gate_jobs = seen_jobs.values().filter(|&&active| active).count();
    Ok(ObservedWorkflowJobs { active_gate_jobs, observed_jobs, reported_total })
}

#[derive(Default)]
struct DependentSweepSummary {
    cancelled_dependent_runs: Vec<WorkflowRunId>,
    skipped_self: usize,
    skipped_inactive: usize,
    skipped_unrelated: usize,
    skipped_unknown_ancestry: usize,
}

/// Convert an elapsed [`Duration`] to milliseconds, rounding any fractional
/// sub-millisecond nanoseconds upward so Layer 3 deadline clamping never
/// overruns the aggregate wall-clock budget.
#[must_use]
pub(crate) fn elapsed_duration_ms(elapsed: Duration) -> u64 {
    let whole_ms = elapsed.as_millis();
    let ceil_ms = if elapsed.subsec_nanos().is_multiple_of(1_000_000) {
        whole_ms
    } else {
        whole_ms.saturating_add(1)
    };
    u64::try_from(ceil_ms).unwrap_or(u64::MAX)
}

fn next_layer3_call_timeout(
    elapsed_ms: &mut dyn FnMut() -> u64,
    layer3_budget_ms: u64,
    phase: &str,
    errors: &mut Vec<String>,
) -> Option<Duration> {
    let elapsed = elapsed_ms();
    if let Some(ms) =
        clamped_layer3_call_timeout_ms(elapsed, layer3_budget_ms, FAIL_FAST_HELPER_TIMEOUT_MS)
    {
        Some(Duration::from_millis(ms))
    } else {
        errors.push(format!(
            "Layer 3 {phase} stopped after reaching {layer3_budget_ms}ms wall-clock budget"
        ));
        None
    }
}

fn collect_active_candidate_runs(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    workflow: &WorkflowFileName,
    layer3_budget_ms: u64,
    elapsed_ms: &mut dyn FnMut() -> u64,
    errors: &mut Vec<String>,
) -> (Vec<ObservedWorkflowRun>, bool) {
    let mut seen_run_ids: BTreeSet<WorkflowRunId> = BTreeSet::new();
    let mut candidates = Vec::new();

    // Sweep all 6 active statuses in forward lifecycle order first, then run a
    // fast [queued, in_progress] reconciliation pass before any compare/cancel
    // calls so transitioning runs cannot slip past the collection window.
    for query_status in
        ACTIVE_WORKFLOW_RUN_STATUSES.into_iter().chain(RECONCILIATION_WORKFLOW_RUN_STATUSES)
    {
        let Some(timeout) =
            next_layer3_call_timeout(elapsed_ms, layer3_budget_ms, "run listing", errors)
        else {
            return (candidates, true);
        };
        let runs_endpoint = format!(
            "repos/{repo_nwo}/actions/workflows/{workflow}/runs?status={}&per_page=100",
            query_status.as_str()
        );
        match run_checked_with_timeout(
            runner,
            "gh",
            &["api", "--paginate", "--slurp", &runs_endpoint],
            repo_root,
            timeout,
        )
        .and_then(|json| parse_workflow_runs_pages(&json))
        {
            Ok(observed) => {
                if classify_workflow_runs_listing(observed.observed_runs, observed.reported_total)
                    == WorkflowRunsListingCompleteness::Truncated
                {
                    errors.push(format!(
                        "truncated GitHub workflow runs listing for status `{}`: observed {} distinct of {} reported runs",
                        query_status.as_str(),
                        observed.observed_runs,
                        observed.reported_total,
                    ));
                }
                for run in observed.runs {
                    if seen_run_ids.insert(run.id) {
                        candidates.push(run);
                    }
                }
            }
            Err(err) => errors.push(err),
        }
    }
    (candidates, false)
}

fn cancel_dependent_runs(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    args: &CiFailFastArgs,
    layer3_budget_ms: u64,
    elapsed_ms: &mut dyn FnMut() -> u64,
    errors: &mut Vec<String>,
) -> DependentSweepSummary {
    let (candidates, exhausted_during_listing) = collect_active_candidate_runs(
        runner,
        repo_root,
        repo_nwo,
        &args.workflow,
        layer3_budget_ms,
        elapsed_ms,
        errors,
    );
    let mut summary = DependentSweepSummary::default();
    if exhausted_during_listing {
        return summary;
    }
    let mut compare_cache: BTreeMap<FullGitSha, AncestryEvidence> = BTreeMap::new();

    for run in candidates {
        let is_self_run = run.id == args.run_id;
        let ancestry = if needs_ancestry_check(is_self_run, run.status) {
            match resolve_candidate_ancestry(
                runner,
                repo_root,
                repo_nwo,
                &args.failed_sha,
                &run.head_sha,
                &mut compare_cache,
                layer3_budget_ms,
                elapsed_ms,
                errors,
            ) {
                Some(evidence) => evidence,
                None => break,
            }
        } else {
            AncestryEvidence::Unknown
        };
        match decide_dependent_run(is_self_run, run.status, ancestry) {
            DependentRunDecision::SkipSelfRun => summary.skipped_self += 1,
            DependentRunDecision::SkipInactive => summary.skipped_inactive += 1,
            DependentRunDecision::SkipUnrelated => summary.skipped_unrelated += 1,
            DependentRunDecision::SkipUnknownAncestry => summary.skipped_unknown_ancestry += 1,
            DependentRunDecision::Cancel => {
                if args.dry_run {
                    summary.cancelled_dependent_runs.push(run.id);
                } else {
                    let Some(timeout) = next_layer3_call_timeout(
                        elapsed_ms,
                        layer3_budget_ms,
                        "dependent cancellation",
                        errors,
                    ) else {
                        break;
                    };
                    if let Err(err) = cancel_workflow_run_with_timeout(
                        runner, repo_root, repo_nwo, run.id, timeout,
                    ) {
                        errors.push(err);
                    } else {
                        summary.cancelled_dependent_runs.push(run.id);
                    }
                }
            }
        }
    }
    summary
}

/// Execute `ci-fail-fast` with an injected [`CommandRunner`] and the real
/// monotonic clock enforcing [`LAYER3_AGGREGATE_BUDGET_MS`].
#[expect(
    clippy::disallowed_methods,
    reason = "wall-clock elapsed-millisecond helper enforces the Layer 3 aggregate deadline"
)]
pub(crate) fn run_with_runner(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut impl CommandRunner,
) -> Result<CiFailFastOutcome, String> {
    let started_at = Instant::now();
    run_with_runner_and_clock(
        repo_root,
        extra_args,
        runner,
        LAYER3_AGGREGATE_BUDGET_MS,
        &mut || elapsed_duration_ms(started_at.elapsed()),
    )
}

/// Execute `ci-fail-fast` with an injected [`CommandRunner`] and deterministic
/// elapsed-millisecond clock for testing Layer 3 aggregate wall-clock budgeting.
pub(crate) fn run_with_runner_and_clock(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut impl CommandRunner,
    layer3_budget_ms: u64,
    elapsed_ms: &mut dyn FnMut() -> u64,
) -> Result<CiFailFastOutcome, String> {
    let args = parse_args(extra_args)?;
    let repo_slug = match &args.repo {
        Some(slug) => slug.clone(),
        None => parse_repo_slug(&run_checked(
            runner,
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            repo_root,
        )?)?,
    };
    let repo_nwo = repo_slug.as_str();
    let mut errors = Vec::new();

    // Layer 3 first under the explicit aggregate wall-clock deadline so
    // cancelling the watcher's own workflow run never terminates Layer 3 early.
    let deps = cancel_dependent_runs(
        runner,
        repo_root,
        repo_nwo,
        &args,
        layer3_budget_ms,
        elapsed_ms,
        &mut errors,
    );
    let layer3_error_count = errors.len();

    // Layer 2 last: paginate jobs in the failing workflow run with distinct
    // job-ID total_count verification, exclude FailFastHelperCheck watcher
    // jobs, treat unknown non-helper statuses fail-safe as active, and cancel
    // the self run only after Layer 3 finishes or hits its aggregate deadline.
    let jobs_endpoint = format!("repos/{repo_nwo}/actions/runs/{}/jobs?per_page=100", args.run_id);
    let mut layer2_probe_failed = false;
    let sibling_probe = match run_checked(
        runner,
        "gh",
        &["api", "--paginate", "--slurp", &jobs_endpoint],
        repo_root,
    )
    .and_then(|json| parse_workflow_jobs_pages(&json))
    {
        Ok(observed) => classify_self_run_siblings(
            observed.active_gate_jobs,
            observed.observed_jobs,
            observed.reported_total,
        ),
        Err(err) => {
            layer2_probe_failed = true;
            errors.push(err);
            SelfRunSiblingProbe::ProbeUnavailable
        }
    };
    let self_run_decision = decide_self_run_cancel(sibling_probe);
    let self_run_cancelled = match self_run_decision {
        SelfRunCancelDecision::SkipNoActiveSiblings => false,
        SelfRunCancelDecision::CancelSelfRun => {
            if args.dry_run {
                false
            } else if let Err(err) = cancel_workflow_run(runner, repo_root, repo_nwo, args.run_id) {
                errors.push(err);
                false
            } else {
                true
            }
        }
    };

    Ok(CiFailFastOutcome {
        repo: repo_slug,
        workflow: args.workflow,
        run_id: args.run_id,
        failed_sha: args.failed_sha,
        dry_run: args.dry_run,
        cancelled_dependent_runs: deps.cancelled_dependent_runs,
        skipped_self: deps.skipped_self,
        skipped_inactive: deps.skipped_inactive,
        skipped_unrelated: deps.skipped_unrelated,
        skipped_unknown_ancestry: deps.skipped_unknown_ancestry,
        self_run_decision,
        self_run_cancelled,
        layer2_probe_failed,
        layer3_error_count,
        errors,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "ancestry resolver threads injected runner, compare cache, and wall-clock deadline"
)]
fn resolve_candidate_ancestry(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    failed_sha: &FullGitSha,
    raw_head_sha: &str,
    compare_cache: &mut BTreeMap<FullGitSha, AncestryEvidence>,
    layer3_budget_ms: u64,
    elapsed_ms: &mut dyn FnMut() -> u64,
    errors: &mut Vec<String>,
) -> Option<AncestryEvidence> {
    let head_sha = match FullGitSha::try_new(raw_head_sha.trim().to_ascii_lowercase()) {
        Ok(sha) => sha,
        Err(err) => {
            errors.push(format!(
                "invalid candidate workflow run `head_sha` `{}`: {err}",
                raw_head_sha.trim()
            ));
            return Some(AncestryEvidence::Unknown);
        }
    };
    if head_sha == *failed_sha {
        return Some(AncestryEvidence::Known(CompareStatus::Identical));
    }
    if let Some(&cached) = compare_cache.get(&head_sha) {
        return Some(cached);
    }
    let timeout =
        next_layer3_call_timeout(elapsed_ms, layer3_budget_ms, "ancestry comparison", errors)?;

    let endpoint = format!("repos/{repo_nwo}/compare/{failed_sha}...{head_sha}");
    let evidence =
        match run_checked_with_timeout(runner, "gh", &["api", &endpoint], repo_root, timeout)
            .and_then(|json| parse_compare_status(&json))
        {
            Ok(status) => AncestryEvidence::Known(status),
            Err(err) => {
                errors.push(err);
                AncestryEvidence::Unknown
            }
        };
    compare_cache.insert(head_sha, evidence);
    Some(evidence)
}

fn cancel_workflow_run(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    run_id: WorkflowRunId,
) -> Result<(), String> {
    let run_id_str = run_id.as_u64().to_string();
    drop(run_checked(
        runner,
        "gh",
        &["run", "cancel", &run_id_str, "--repo", repo_nwo],
        repo_root,
    )?);
    Ok(())
}

fn cancel_workflow_run_with_timeout(
    runner: &mut impl CommandRunner,
    repo_root: &Path,
    repo_nwo: &str,
    run_id: WorkflowRunId,
    timeout: Duration,
) -> Result<(), String> {
    let run_id_str = run_id.as_u64().to_string();
    drop(run_checked_with_timeout(
        runner,
        "gh",
        &["run", "cancel", &run_id_str, "--repo", repo_nwo],
        repo_root,
        timeout,
    )?);
    Ok(())
}

/// Render a human-readable summary of a completed or dry-run `ci-fail-fast` execution.
#[must_use]
pub(crate) fn format_outcome(outcome: &CiFailFastOutcome) -> String {
    let mode = if outcome.dry_run { " (dry-run)" } else { "" };
    let short_sha = &outcome.failed_sha.as_str()[..9];
    let dep_ids = if outcome.cancelled_dependent_runs.is_empty() {
        "none".to_owned()
    } else {
        outcome
            .cancelled_dependent_runs
            .iter()
            .map(|id| id.as_u64().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let dep_label = if outcome.dry_run { "would cancel" } else { "cancelled" };
    let self_note = match outcome.self_run_decision {
        SelfRunCancelDecision::SkipNoActiveSiblings => {
            "skipped (no active sibling jobs)".to_owned()
        }
        SelfRunCancelDecision::CancelSelfRun => {
            if outcome.dry_run {
                format!("would cancel run {}", outcome.run_id.as_u64())
            } else if outcome.self_run_cancelled {
                format!("cancelled run {}", outcome.run_id.as_u64())
            } else {
                format!("failed to cancel run {}", outcome.run_id.as_u64())
            }
        }
    };
    let error_note = if outcome.errors.is_empty() {
        "0".to_owned()
    } else {
        format!("{} ({})", outcome.errors.len(), outcome.errors.join("; "))
    };
    format!(
        "ci-fail-fast{mode}: repo={} workflow={} run={} sha={short_sha}\n  dependents ({dep_label}): {dep_ids}\n  skipped: self={} inactive={} unrelated={} unknown_ancestry={}\n  self-run: {self_note}\n  errors: {error_note}\n",
        outcome.repo,
        outcome.workflow,
        outcome.run_id,
        outcome.skipped_self,
        outcome.skipped_inactive,
        outcome.skipped_unrelated,
        outcome.skipped_unknown_ancestry,
    )
}

#[cfg(test)]
#[path = "../tests/unit/ci_fail_fast.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/ci_fail_fast.rs"]
mod proptests;
