//! Pure read-only `Scheduler` ranking, submission planning, and prefix verification
//! over [`symbiote_kernel::ExecutionView`].

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ops::Deref;

use symbiote_kernel::{CreatedJobSummary, ExecutionView, JobId, SessionId, UnmatchedDataToken};

use crate::domain::{
    AdmissionCount, BlockedCounts, Capacity, CreatedJobCount, DispositionKind, ReadyWorkState,
    UnmatchedTokenState,
};
use crate::policy::{Ranker, SchedulerPolicy};
#[cfg(verus_keep_ghost)]
use crate::proofs::spec_job_precedes;
use crate::proofs::{
    EligibleQueueCounts, PlannedDisposition, plan_disposition_action_with_eligible, selected_count,
};

/// Maximum number of `JobId`s permitted in one [`SelectedBatch`] (`1024`, matching `Capacity`).
pub const MAX_SELECTED_BATCH: usize = 1024;

/// Rejection returned when a candidate [`SelectedBatch`] violates non-emptiness,
/// capacity bounds, or `JobId` uniqueness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SelectedBatchError {
    /// The selected batch contains zero `JobId`s.
    #[error("selected job batch must contain at least one job")]
    Empty,
    /// The selected batch exceeds [`MAX_SELECTED_BATCH`].
    #[error("selected job batch count {count} exceeds maximum {max}")]
    TooMany {
        /// Number of supplied `JobId`s.
        count: usize,
        /// Maximum permitted `JobId`s.
        max: usize,
    },
    /// The selected batch repeats a `JobId`.
    #[error("selected job batch contains duplicate job {0}")]
    DuplicateJobId(JobId),
}

/// Validated non-empty, duplicate-free, ordered batch of `JobId`s (`1..=1024`)
/// selected for submission.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct SelectedBatch {
    items: Vec<JobId>,
}

impl SelectedBatch {
    /// Validate and construct a non-empty, duplicate-free [`SelectedBatch`].
    ///
    /// # Errors
    ///
    /// Returns [`SelectedBatchError`] when `jobs` is empty, exceeds
    /// [`MAX_SELECTED_BATCH`], or contains a duplicate [`JobId`].
    pub fn try_new(jobs: Vec<JobId>) -> Result<Self, SelectedBatchError> {
        if jobs.is_empty() {
            return Err(SelectedBatchError::Empty);
        }
        if jobs.len() > MAX_SELECTED_BATCH {
            return Err(SelectedBatchError::TooMany { count: jobs.len(), max: MAX_SELECTED_BATCH });
        }
        let mut seen = BTreeSet::new();
        for &job_id in &jobs {
            if !seen.insert(job_id) {
                return Err(SelectedBatchError::DuplicateJobId(job_id));
            }
        }
        Ok(Self { items: jobs })
    }

    /// Construct a [`SelectedBatch`] totally from a non-empty ranked sequence of
    /// distinct `JobId`s already proven to satisfy `1 <= items.len() <= 1024`.
    const fn from_proven_non_empty_unique(items: Vec<JobId>) -> Self {
        Self { items }
    }

    /// Return the highest-ranked [`JobId`] in this guaranteed non-empty batch.
    #[inline]
    #[must_use]
    pub fn first(&self) -> JobId {
        self.items[0]
    }

    /// Borrow the validated non-empty [`JobId`] slice in ranked order.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[JobId] {
        &self.items
    }

    /// Consume this [`SelectedBatch`] and return the underlying `Vec<JobId>`.
    #[inline]
    #[must_use]
    pub fn into_vec(self) -> Vec<JobId> {
        self.items
    }
}

impl Deref for SelectedBatch {
    type Target = [JobId];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl AsRef<[JobId]> for SelectedBatch {
    #[inline]
    fn as_ref(&self) -> &[JobId] {
        &self.items
    }
}

impl IntoIterator for SelectedBatch {
    type Item = JobId;
    type IntoIter = std::vec::IntoIter<JobId>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

impl<'a> IntoIterator for &'a SelectedBatch {
    type Item = &'a JobId;
    type IntoIter = std::slice::Iter<'a, JobId>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for SelectedBatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Vec::<JobId>::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Rejection returned when a candidate [`UnmatchedTokenBatch`] is empty or
/// repeats an unmatched token slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnmatchedTokenBatchError {
    /// The unmatched token batch contains zero tokens.
    #[error("stuck disposition must contain at least one unmatched token")]
    Empty,
    /// Two entries reference the same `(scope, place, token_index)` slot.
    #[error(
        "stuck disposition repeats unmatched token at scope {}, place {}, index {}",
        .0.scope,
        .0.place,
        .0.token_index
    )]
    DuplicateToken(UnmatchedDataToken),
}

/// Validated non-empty, slot-unique batch of [`UnmatchedDataToken`] diagnostics
/// backing [`SessionDisposition::Stuck`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct UnmatchedTokenBatch {
    items: Vec<UnmatchedDataToken>,
}

impl UnmatchedTokenBatch {
    /// Validate and construct a non-empty, slot-unique [`UnmatchedTokenBatch`].
    ///
    /// # Errors
    ///
    /// Returns [`UnmatchedTokenBatchError`] when `tokens` is empty or repeats a
    /// `(scope, place, token_index)` slot.
    pub fn try_new(tokens: Vec<UnmatchedDataToken>) -> Result<Self, UnmatchedTokenBatchError> {
        if tokens.is_empty() {
            return Err(UnmatchedTokenBatchError::Empty);
        }
        let mut seen = BTreeSet::new();
        for &tok in &tokens {
            if !seen.insert((tok.scope, tok.place, tok.token_index)) {
                return Err(UnmatchedTokenBatchError::DuplicateToken(tok));
            }
        }
        Ok(Self { items: tokens })
    }

    /// Construct an [`UnmatchedTokenBatch`] totally from a non-empty sequence of
    /// distinct `(scope, place, token_index)` slots returned by [`ExecutionView`].
    const fn from_proven_non_empty_unique(items: Vec<UnmatchedDataToken>) -> Self {
        Self { items }
    }

    /// Borrow the validated non-empty [`UnmatchedDataToken`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[UnmatchedDataToken] {
        &self.items
    }

    /// Consume this [`UnmatchedTokenBatch`] and return the underlying `Vec<UnmatchedDataToken>`.
    #[inline]
    #[must_use]
    pub fn into_vec(self) -> Vec<UnmatchedDataToken> {
        self.items
    }
}

impl Deref for UnmatchedTokenBatch {
    type Target = [UnmatchedDataToken];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl AsRef<[UnmatchedDataToken]> for UnmatchedTokenBatch {
    #[inline]
    fn as_ref(&self) -> &[UnmatchedDataToken] {
        &self.items
    }
}

impl IntoIterator for UnmatchedTokenBatch {
    type Item = UnmatchedDataToken;
    type IntoIter = std::vec::IntoIter<UnmatchedDataToken>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

impl<'a> IntoIterator for &'a UnmatchedTokenBatch {
    type Item = &'a UnmatchedDataToken;
    type IntoIter = std::slice::Iter<'a, UnmatchedDataToken>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for UnmatchedTokenBatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Vec::<UnmatchedDataToken>::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Four-state read-only `Scheduler` output computed from an [`ExecutionView`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SessionDisposition {
    /// Non-empty ranked prefix of distinct `Created` `JobId`s selected for submission
    /// within remaining admission capacity.
    Selected(SelectedBatch),
    /// New submissions are blocked by exhausted capacity or active admitted `Job`s.
    Blocked(BlockedCounts),
    /// Unmatched guarded `Token`s exist with zero `Created` `Job`s, zero admitted `Job`s,
    /// zero ready transitions, and zero pending expansions.
    Stuck(UnmatchedTokenBatch),
    /// Quiescent `Session` awaiting transition materialization, expansion admission,
    /// or continuation after root exit.
    Waiting,
}

impl SessionDisposition {
    /// Return the closed [`DispositionKind`] classification of this disposition.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> DispositionKind {
        match self {
            Self::Selected(_) => DispositionKind::Selected,
            Self::Blocked(_) => DispositionKind::Blocked,
            Self::Stuck(_) => DispositionKind::Stuck,
            Self::Waiting => DispositionKind::Waiting,
        }
    }
}

verin::verus! {
    /// Order two `Job`s by `Ranker` key, then `CausalDepth`, then `JobId`.
    ///
    /// `rank_order` is the order of the two `Ranker` keys. Each pair holds the raw
    /// `CausalDepth` and the `JobId` of one `Job`. Two distinct `Job`s never compare as
    /// `Equal`, because their `JobId`s differ.
    #[must_use]
    pub(crate) fn compare_job_order(
        rank_order: Ordering,
        lhs: (u16, JobId),
        rhs: (u16, JobId),
    ) -> (out: Ordering)
        ensures
            out == Ordering::Less <==> spec_job_precedes(rank_order, lhs, rhs),
            out == Ordering::Equal
                <==> (rank_order == Ordering::Equal && lhs.0 == rhs.0 && lhs.1@ == rhs.1@),
    {
        match rank_order {
            Ordering::Less => Ordering::Less,
            Ordering::Greater => Ordering::Greater,
            Ordering::Equal => {
                let (lhs_id, rhs_id) = (lhs.1.as_u64(), rhs.1.as_u64());
                if lhs.0 < rhs.0 || (lhs.0 == rhs.0 && lhs_id < rhs_id) {
                    Ordering::Less
                } else if lhs.0 == rhs.0 && lhs_id == rhs_id {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
        }
    }
}

fn cmp_ranked_jobs<K: Ord>(
    lhs: &(K, &CreatedJobSummary),
    rhs: &(K, &CreatedJobSummary),
) -> Ordering {
    let ((lhs_key, lhs_job), (rhs_key, rhs_job)) = (lhs, rhs);
    compare_job_order(
        lhs_key.cmp(rhs_key),
        (lhs_job.causal_depth.as_u16(), lhs_job.job_id),
        (rhs_job.causal_depth.as_u16(), rhs_job.job_id),
    )
}

/// Rank `Created` `Job` summaries into a deterministic total submission order.
///
/// Orders entries by ascending `(ranker.rank(job), job.causal_depth, job.job_id)`.
/// Because distinct `Job`s carry distinct `JobId`s, the resulting `Vec<JobId>`
/// is invariant to input slice permutation and replay order.
#[must_use]
pub fn rank_created_jobs<R: Ranker>(jobs: &[CreatedJobSummary], ranker: &R) -> Vec<JobId> {
    let mut keyed: Vec<(R::Key, &CreatedJobSummary)> =
        jobs.iter().map(|job| (ranker.rank(job), job)).collect();
    keyed.sort_by(cmp_ranked_jobs);
    keyed.into_iter().map(|(_, job)| job.job_id).collect()
}

/// Four-state read-only `Scheduler` diagnosis output for non-mutating tick classification.
///
/// Both `Selected` and `Blocked` carry Verus-proven non-empty [`BlockedCounts`] so
/// drain-only and paused-admission diagnosis maps totally to `TickOutcome` without
/// recomputing counts or falling back to `Idle`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DiagnosisDisposition {
    /// `Created` `Job`s could be submitted within capacity; carries Verus-proven non-empty counts.
    Selected(BlockedCounts),
    /// New submissions are blocked by exhausted capacity or active admitted `Job`s.
    Blocked(BlockedCounts),
    /// Unmatched guarded `Token`s exist with zero `Created` `Job`s, zero admitted `Job`s,
    /// zero ready transitions, and zero pending expansions.
    Stuck(UnmatchedTokenBatch),
    /// Quiescent `Session` awaiting transition materialization, expansion admission,
    /// or continuation after root exit.
    Waiting,
}

fn compute_planned_disposition(
    view: ExecutionView<'_>,
    capacity: Capacity,
) -> (PlannedDisposition, Vec<CreatedJobSummary>, Vec<UnmatchedDataToken>) {
    let total_created = view.created_jobs();
    let eligible_created = view.submittable_created_jobs();
    let admitted = AdmissionCount::try_from_usize(view.admission_count())
        .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
    let total_created_count = CreatedJobCount::try_from_usize(total_created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
    let eligible_created_count = CreatedJobCount::try_from_usize(eligible_created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
    let (ready_work, unmatched) = if admitted.as_usize() == 0 && total_created.is_empty() {
        if !view.ready_atomic_transitions().is_empty()
            || !view.ready_composite_entries().is_empty()
            || !view.ready_composite_exits().is_empty()
            || !view.pending_expansions().is_empty()
        {
            (ReadyWorkState::Available, Vec::new())
        } else {
            (ReadyWorkState::None, view.unmatched_guarded_tokens())
        }
    } else {
        (ReadyWorkState::None, Vec::new())
    };
    let unmatched_state =
        if unmatched.is_empty() { UnmatchedTokenState::None } else { UnmatchedTokenState::Present };
    let queue_counts = EligibleQueueCounts::try_new(total_created_count, eligible_created_count)
        .unwrap_or(EligibleQueueCounts::all_eligible(total_created_count));
    let planned = plan_disposition_action_with_eligible(
        capacity,
        admitted,
        queue_counts,
        unmatched_state,
        ready_work,
    );
    (planned, eligible_created, unmatched)
}

fn compute_session_planned_disposition(
    view: ExecutionView<'_>,
    capacity: Capacity,
    session: SessionId,
) -> (PlannedDisposition, Vec<CreatedJobSummary>, Vec<UnmatchedDataToken>) {
    let total_created = view.session_created_jobs(session);
    let eligible_created: Vec<CreatedJobSummary> = view
        .submittable_created_jobs()
        .into_iter()
        .filter(|job| job.session_id == session)
        .collect();
    let global_admitted = AdmissionCount::try_from_usize(view.admission_count())
        .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
    let session_admitted = AdmissionCount::try_from_usize(view.session_admission_count(session))
        .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
    let total_created_count = CreatedJobCount::try_from_usize(total_created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
    let eligible_created_count = CreatedJobCount::try_from_usize(eligible_created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
    let queue_counts = EligibleQueueCounts::try_new(total_created_count, eligible_created_count)
        .unwrap_or(EligibleQueueCounts::all_eligible(total_created_count));
    if eligible_created.is_empty() && total_created.is_empty() && session_admitted.as_usize() == 0 {
        let (ready_work, unmatched) = if view.session_has_ready_work(session) {
            (ReadyWorkState::Available, Vec::new())
        } else {
            let session_unmatched: Vec<UnmatchedDataToken> = view
                .unmatched_guarded_tokens()
                .into_iter()
                .filter(|t| t.session_id == session)
                .collect();
            (ReadyWorkState::None, session_unmatched)
        };
        let unmatched_state = if unmatched.is_empty() {
            UnmatchedTokenState::None
        } else {
            UnmatchedTokenState::Present
        };
        let planned = plan_disposition_action_with_eligible(
            capacity,
            session_admitted,
            queue_counts,
            unmatched_state,
            ready_work,
        );
        return (planned, eligible_created, unmatched);
    }
    let planned = plan_disposition_action_with_eligible(
        capacity,
        global_admitted,
        queue_counts,
        UnmatchedTokenState::None,
        ReadyWorkState::None,
    );
    (planned, eligible_created, Vec::new())
}

fn plan_submissions_inner(
    view: ExecutionView<'_>,
    capacity: Capacity,
    rank_jobs: &dyn Fn(&[CreatedJobSummary]) -> Vec<JobId>,
) -> SessionDisposition {
    let (planned, created, unmatched) = compute_planned_disposition(view, capacity);
    match planned {
        PlannedDisposition::Selected(selected) => {
            let mut ranked = rank_jobs(&created);
            ranked.truncate(selected.batch_len());
            SessionDisposition::Selected(SelectedBatch::from_proven_non_empty_unique(ranked))
        }
        PlannedDisposition::Blocked(counts) => SessionDisposition::Blocked(counts),
        PlannedDisposition::Stuck => {
            SessionDisposition::Stuck(UnmatchedTokenBatch::from_proven_non_empty_unique(unmatched))
        }
        PlannedDisposition::Waiting => SessionDisposition::Waiting,
    }
}

fn plan_diagnosis_inner(view: ExecutionView<'_>, capacity: Capacity) -> DiagnosisDisposition {
    let (planned, _created, unmatched) = compute_planned_disposition(view, capacity);
    match planned {
        PlannedDisposition::Selected(selected) => DiagnosisDisposition::Selected(selected.counts()),
        PlannedDisposition::Blocked(counts) => DiagnosisDisposition::Blocked(counts),
        PlannedDisposition::Stuck => DiagnosisDisposition::Stuck(
            UnmatchedTokenBatch::from_proven_non_empty_unique(unmatched),
        ),
        PlannedDisposition::Waiting => DiagnosisDisposition::Waiting,
    }
}

/// Compute the four-state read-only [`DiagnosisDisposition`] over `view` and `policy`
/// without ranking jobs or mutating kernel state.
#[inline]
#[must_use]
pub fn plan_diagnosis<R: Ranker>(
    view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
) -> DiagnosisDisposition {
    plan_diagnosis_inner(*view, policy.capacity())
}

/// Compute the four-state [`SessionDisposition`] over a read-only [`ExecutionView`].
///
/// Enforces strict priority `Selected` > `Blocked` > `Stuck` > `Waiting`
/// without mutating kernel state:
/// 1. `Selected` when `Created` `Job`s exist and remaining capacity is positive.
/// 2. `Blocked` when `Created` `Job`s or admitted `Job`s exist without available submission capacity.
/// 3. `Stuck` when unmatched guarded `Token`s exist with zero ready atomic transitions,
///    zero ready composite entries, zero ready composite exits, and zero pending expansions.
/// 4. `Waiting` otherwise.
#[must_use]
pub fn plan_submissions<R: Ranker>(
    view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
) -> SessionDisposition {
    plan_submissions_inner(*view, policy.capacity(), &|jobs| {
        rank_created_jobs(jobs, policy.ranker())
    })
}

/// Compute the four-state [`SessionDisposition`] scoped strictly to one `SessionId`
/// over a read-only [`ExecutionView`] while respecting shared admission [`Capacity`].
#[must_use]
pub fn plan_session_submissions<R: Ranker>(
    view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
    session: SessionId,
) -> SessionDisposition {
    let (planned, created, unmatched) =
        compute_session_planned_disposition(*view, policy.capacity(), session);
    match planned {
        PlannedDisposition::Selected(selected) => {
            let mut ranked = rank_created_jobs(&created, policy.ranker());
            ranked.truncate(selected.batch_len());
            SessionDisposition::Selected(SelectedBatch::from_proven_non_empty_unique(ranked))
        }
        PlannedDisposition::Blocked(counts) => SessionDisposition::Blocked(counts),
        PlannedDisposition::Stuck => {
            SessionDisposition::Stuck(UnmatchedTokenBatch::from_proven_non_empty_unique(unmatched))
        }
        PlannedDisposition::Waiting => SessionDisposition::Waiting,
    }
}

/// Verify that `submitted_batch` obeys the strict ranked-prefix admission contract.
///
/// Returns `true` if and only if `submitted_batch` stays within remaining
/// admission capacity and forms an exact prefix of
/// `rank_created_jobs(&view.submittable_created_jobs(), policy.ranker())` without skipping,
/// reordering, duplicating, or substituting any `JobId`.
#[must_use]
pub fn verify_ranked_prefix<R: Ranker>(
    view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
    submitted_batch: &[JobId],
) -> bool {
    let created = view.submittable_created_jobs();
    let admitted = AdmissionCount::try_from_usize(view.admission_count())
        .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
    let created_count = CreatedJobCount::try_from_usize(created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
    let max_batch = selected_count(policy.capacity(), admitted, created_count);
    if submitted_batch.len() > max_batch {
        return false;
    }
    let ranked = rank_created_jobs(&created, policy.ranker());
    ranked.starts_with(submitted_batch)
}

#[cfg(test)]
#[path = "../tests/unit/plan_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/unit/plan.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/plan.rs"]
mod proptests;
