//! Pure read-only `Scheduler` ranking, submission planning, and prefix verification
//! over [`symbiote_kernel::ExecutionView`].

use std::collections::BTreeSet;
use std::fmt;
use std::ops::Deref;

use symbiote_kernel::{CreatedJobSummary, ExecutionView, JobId, UnmatchedDataToken};

use crate::domain::{AdmissionCount, BlockedCounts, Capacity, CreatedJobCount, DispositionKind};
use crate::policy::{Ranker, SchedulerPolicy};
use crate::proofs::{selected_batch_limit, selected_count};

/// Maximum number of `JobId`s permitted in one [`SelectedBatch`] (`1024`, matching `Capacity`).
pub const MAX_SELECTED_BATCH: usize = 1024;

/// Rejection returned when a candidate [`SelectedBatch`] violates non-emptiness,
/// capacity bounds, or `JobId` uniqueness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedBatchError {
    /// The selected batch contains zero `JobId`s.
    Empty,
    /// The selected batch exceeds [`MAX_SELECTED_BATCH`].
    TooMany {
        /// Number of supplied `JobId`s.
        count: usize,
        /// Maximum permitted `JobId`s.
        max: usize,
    },
    /// The selected batch repeats a `JobId`.
    DuplicateJobId(JobId),
}

impl fmt::Display for SelectedBatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("selected job batch must contain at least one job"),
            Self::TooMany { count, max } => {
                write!(f, "selected job batch count {count} exceeds maximum {max}")
            }
            Self::DuplicateJobId(id) => {
                write!(f, "selected job batch contains duplicate job {id}")
            }
        }
    }
}

impl std::error::Error for SelectedBatchError {}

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
    /// distinct `JobId`s bounded by a Verus-verified [`Capacity`] (`1..=1024`).
    fn from_non_empty_unique_ranked(
        first: JobId,
        rest: impl IntoIterator<Item = JobId>,
        limit: Capacity,
    ) -> Self {
        let cap = limit.as_usize();
        let mut items = Vec::with_capacity(cap);
        items.push(first);
        items.extend(rest.into_iter().take(cap - 1));
        Self { items }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmatchedTokenBatchError {
    /// The unmatched token batch contains zero tokens.
    Empty,
    /// Two entries reference the same `(scope, place, token_index)` slot.
    DuplicateToken(UnmatchedDataToken),
}

impl fmt::Display for UnmatchedTokenBatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => {
                f.write_str("stuck disposition must contain at least one unmatched token")
            }
            Self::DuplicateToken(tok) => write!(
                f,
                "stuck disposition repeats unmatched token at scope {}, place {}, index {}",
                tok.scope, tok.place, tok.token_index
            ),
        }
    }
}

impl std::error::Error for UnmatchedTokenBatchError {}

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
    fn from_non_empty_unique(
        first: UnmatchedDataToken,
        rest: impl IntoIterator<Item = UnmatchedDataToken>,
    ) -> Self {
        let mut items = vec![first];
        items.extend(rest);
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

fn cmp_ranked_jobs<K: Ord>(
    lhs: &(K, &CreatedJobSummary),
    rhs: &(K, &CreatedJobSummary),
) -> std::cmp::Ordering {
    lhs.0
        .cmp(&rhs.0)
        .then_with(|| lhs.1.causal_depth.cmp(&rhs.1.causal_depth))
        .then_with(|| lhs.1.job_id.cmp(&rhs.1.job_id))
}

fn rank_non_empty_created_jobs<R: Ranker>(
    first: &CreatedJobSummary,
    rest: &[CreatedJobSummary],
    ranker: &R,
) -> (JobId, Vec<JobId>) {
    let mut best = (ranker.rank(first), first);
    let mut others: Vec<(R::Key, &CreatedJobSummary)> = Vec::with_capacity(rest.len());
    for job in rest {
        let candidate = (ranker.rank(job), job);
        if cmp_ranked_jobs(&candidate, &best).is_lt() {
            others.push(best);
            best = candidate;
        } else {
            others.push(candidate);
        }
    }
    others.sort_by(cmp_ranked_jobs);
    (best.1.job_id, others.into_iter().map(|(_, job)| job.job_id).collect())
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
    let created = view.created_jobs();
    let admitted = AdmissionCount::try_new(view.admission_count())
        .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
    let created_count = CreatedJobCount::try_new(created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());

    if let Ok(counts) = BlockedCounts::try_new(admitted, created_count) {
        if let Some((first, rest)) = created.split_first()
            && let Some(batch_limit) =
                selected_batch_limit(policy.capacity(), admitted, created_count)
        {
            let (top_job, rest_jobs) = rank_non_empty_created_jobs(first, rest, policy.ranker());
            SessionDisposition::Selected(SelectedBatch::from_non_empty_unique_ranked(
                top_job,
                rest_jobs,
                batch_limit,
            ))
        } else {
            SessionDisposition::Blocked(counts)
        }
    } else if !view.ready_atomic_transitions().is_empty()
        || !view.ready_composite_entries().is_empty()
        || !view.ready_composite_exits().is_empty()
        || !view.pending_expansions().is_empty()
    {
        SessionDisposition::Waiting
    } else {
        let mut unmatched_iter = view.unmatched_guarded_tokens().into_iter();
        if let Some(first) = unmatched_iter.next() {
            SessionDisposition::Stuck(UnmatchedTokenBatch::from_non_empty_unique(
                first,
                unmatched_iter,
            ))
        } else {
            SessionDisposition::Waiting
        }
    }
}

/// Verify that `submitted_batch` obeys the strict ranked-prefix admission contract.
///
/// Returns `true` if and only if `submitted_batch` stays within remaining
/// admission capacity and forms an exact prefix of
/// `rank_created_jobs(&view.created_jobs(), policy.ranker())` without skipping,
/// reordering, duplicating, or substituting any `JobId`.
#[must_use]
pub fn verify_ranked_prefix<R: Ranker>(
    view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
    submitted_batch: &[JobId],
) -> bool {
    let created = view.created_jobs();
    let admitted = AdmissionCount::try_new(view.admission_count())
        .unwrap_or(AdmissionCount::const_new::<2_147_483_647>());
    let created_count = CreatedJobCount::try_new(created.len())
        .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>());
    let max_batch = selected_count(policy.capacity(), admitted, created_count);
    if submitted_batch.len() > max_batch {
        return false;
    }
    let ranked = rank_created_jobs(&created, policy.ranker());
    ranked.starts_with(submitted_batch)
}

#[cfg(test)]
mod test_support {
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, ScopeInstanceId, SessionId,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    pub(super) fn apply_all(commands: Vec<Command>) -> Option<ExecutionState> {
        commands.into_iter().enumerate().try_fold(ExecutionState::new(), |mut state, (idx, cmd)| {
            EventId::try_new(1, (idx as u64) + 1)
                .ok()
                .and_then(|eid| state.apply(Proposal::new(eid, cmd)).ok())
                .map(|_| state)
        })
    }

    pub(super) fn single_atomic_workflow(
        cap: CapabilityId,
        guard: Option<GuardTag>,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        Transition::try_atomic(t1, vec![InputPort::dependency(p1, guard)], vec![p2], cap)
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
    }

    pub(super) fn single_composite_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        single_atomic_workflow(CapabilityId::const_new::<2>(), None)
            .and_then(|child| {
                Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    child,
                )
                .ok()
            })
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
    }

    pub(super) fn parallel_workflow(
        branch_count: usize,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let entry = PlaceId::const_new::<1>();
        let exit = PlaceId::const_new::<2>();
        let mut places = vec![entry, exit];
        let mut branch_in = Vec::with_capacity(branch_count);
        let mut branch_out = Vec::with_capacity(branch_count);
        for idx in 0..branch_count {
            let pin_raw = u16::try_from(idx * 2 + 3).ok();
            let pout_raw = u16::try_from(idx * 2 + 4).ok();
            let pair = pin_raw
                .and_then(|v| PlaceId::try_new(v).ok())
                .zip(pout_raw.and_then(|v| PlaceId::try_new(v).ok()));
            let (pin, pout) = pair.unwrap_or((entry, exit));
            places.push(pin);
            places.push(pout);
            branch_in.push(pin);
            branch_out.push(pout);
        }

        let fork = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(entry, None)],
            branch_in.clone(),
            CapabilityId::const_new::<1>(),
        )
        .ok();
        let branches: Option<Vec<_>> = branch_in
            .iter()
            .zip(branch_out.iter())
            .enumerate()
            .map(|(idx, (&pin, &pout))| {
                u16::try_from(idx + 2)
                    .ok()
                    .and_then(|v| TransitionId::try_new(v).ok())
                    .zip(
                        u16::try_from(branch_count + 1 - idx)
                            .ok()
                            .and_then(|v| CapabilityId::try_new(v).ok()),
                    )
                    .and_then(|(tid, cap)| {
                        Transition::try_atomic(
                            tid,
                            vec![InputPort::dependency(pin, None)],
                            vec![pout],
                            cap,
                        )
                        .ok()
                    })
            })
            .collect();
        let join = u16::try_from(branch_count + 2)
            .ok()
            .and_then(|v| TransitionId::try_new(v).ok())
            .and_then(|tid| {
                let inputs =
                    branch_out.into_iter().map(|p| InputPort::dependency(p, None)).collect();
                Transition::try_atomic(tid, inputs, vec![exit], CapabilityId::const_new::<2>()).ok()
            });

        fork.zip(branches)
            .zip(join)
            .and_then(|((f, mut bs), j)| {
                let mut transitions = Vec::with_capacity(bs.len() + 2);
                transitions.push(f);
                transitions.append(&mut bs);
                transitions.push(j);
                PetriNet::try_new(places, transitions).ok()
            })
            .and_then(|net| WorkflowNet::try_new(net, entry, exit, Vec::new()).ok())
    }

    pub(super) fn build_parallel_state(
        branches: usize,
        submit_count: usize,
    ) -> Option<ExecutionState> {
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        parallel_workflow(branches).and_then(|wf| {
            let mut cmds = vec![
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                },
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
                Command::SubmitJob { job: JobId::const_new::<1>(), deadline_epoch_ms: None },
                Command::MarkRunning { job: JobId::const_new::<1>() },
                Command::ReportSuccess {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    output_context_id: ctx,
                    proposed_expansion: None,
                },
            ];
            for idx in 0..branches {
                let pair = JobId::try_new((idx as u64) + 2)
                    .ok()
                    .zip(u16::try_from(idx + 2).ok().and_then(|v| TransitionId::try_new(v).ok()));
                let (job, transition) =
                    pair.unwrap_or((JobId::const_new::<2>(), TransitionId::const_new::<2>()));
                cmds.push(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition,
                    selected_indices: vec![0],
                });
            }
            for idx in 0..submit_count.min(branches) {
                let job = JobId::try_new((idx as u64) + 2).unwrap_or(JobId::const_new::<2>());
                cmds.push(Command::SubmitJob { job, deadline_epoch_ms: None });
            }
            apply_all(cmds)
        })
    }

    pub(super) fn guarded_with_sibling(
        sibling_is_composite: bool,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let t_fork = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok();
        let t_guarded = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, Some(GuardTag::const_new::<99>()))],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok();
        let t_sibling = if sibling_is_composite {
            single_atomic_workflow(CapabilityId::const_new::<7>(), None).and_then(|child| {
                Transition::try_composite(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    child,
                )
                .ok()
            })
        } else {
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                CapabilityId::const_new::<3>(),
            )
            .ok()
        };
        let t_join = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
            vec![p6],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        t_fork
            .zip(t_guarded)
            .zip(t_sibling.zip(t_join))
            .and_then(|((f, g), (s, j))| {
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![f, g, s, j]).ok()
            })
            .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
    }

    pub(super) fn build_ready_work_state(mode: u8) -> Option<ExecutionState> {
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        match mode {
            0 => Some(ExecutionState::new()),
            1 => single_atomic_workflow(
                CapabilityId::const_new::<1>(),
                Some(GuardTag::const_new::<2>()),
            )
            .and_then(|workflow| {
                apply_all(vec![Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                }])
            }),
            2 => {
                single_atomic_workflow(CapabilityId::const_new::<1>(), None).and_then(|workflow| {
                    apply_all(vec![Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                    }])
                })
            }
            3 => single_composite_workflow().and_then(|workflow| {
                apply_all(vec![Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                }])
            }),
            4 => single_composite_workflow().and_then(|workflow| {
                let child_scope = ScopeInstanceId::const_new::<2>();
                apply_all(vec![
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                    },
                    Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: ctx,
                    },
                    Command::CreateJob {
                        scope: child_scope,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<1>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    },
                ])
            }),
            _ => single_atomic_workflow(CapabilityId::const_new::<1>(), None)
                .zip(single_atomic_workflow(CapabilityId::const_new::<2>(), None))
                .and_then(|(workflow, exp)| {
                    apply_all(vec![
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                        },
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                        },
                        Command::MarkRunning { job: JobId::const_new::<1>() },
                        Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: Some(exp),
                        },
                    ])
                }),
        }
    }

    fn enlarged_generator_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p_loop = PlaceId::const_new::<2>();
        let p2 = PlaceId::const_new::<3>();
        let p3 = PlaceId::const_new::<4>();
        let mut gen_outputs = Vec::with_capacity(64);
        gen_outputs.push(p_loop);
        gen_outputs.resize(64, p2);
        let t_start = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p_loop],
            CapabilityId::const_new::<1>(),
        )
        .ok();
        let t_gen = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_loop, None)],
            gen_outputs,
            CapabilityId::const_new::<2>(),
        )
        .ok();
        let t_work = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p2, None)],
            vec![p3],
            CapabilityId::const_new::<3>(),
        )
        .ok();
        t_start
            .zip(t_gen)
            .zip(t_work)
            .and_then(|((s, g), w)| PetriNet::try_new(vec![p1, p_loop, p2, p3], vec![s, g, w]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok())
    }

    pub(super) fn build_enlarged_created_state(work_jobs: usize) -> Option<ExecutionState> {
        let workflow = enlarged_generator_workflow()?;
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let mut state = ExecutionState::with_max_events(work_jobs.saturating_add(16_384));
        let mut seq: u64 = 0;
        let mut apply_cmd = |cmd: Command| -> Option<()> {
            seq += 1;
            let eid = EventId::try_new(1, seq).ok()?;
            drop(state.apply(Proposal::new(eid, cmd)).ok()?);
            Some(())
        };

        apply_cmd(Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow,
            initial_context_id: ctx,
            entry_outcome: tag,
        })?;

        let mut next_job_id: u64 = 1;
        let start_job = JobId::const_new::<1>();
        for cmd in [
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: start_job,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
            },
            Command::SubmitJob { job: start_job, deadline_epoch_ms: None },
            Command::MarkRunning { job: start_job },
            Command::ReportSuccess {
                job: start_job,
                outcome: tag,
                output_context_id: ctx,
                proposed_expansion: None,
            },
        ] {
            apply_cmd(cmd)?;
        }

        let mut created_work: usize = 0;
        let mut first_work_job: Option<JobId> = None;
        while created_work < work_jobs {
            next_job_id += 1;
            let gen_job = JobId::try_new(next_job_id).ok()?;
            for cmd in [
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: gen_job,
                    transition: TransitionId::const_new::<2>(),
                    selected_indices: vec![0],
                },
                Command::SubmitJob { job: gen_job, deadline_epoch_ms: None },
                Command::MarkRunning { job: gen_job },
                Command::ReportSuccess {
                    job: gen_job,
                    outcome: tag,
                    output_context_id: ctx,
                    proposed_expansion: None,
                },
            ] {
                apply_cmd(cmd)?;
            }

            let batch = (work_jobs - created_work).min(63);
            for remaining_in_batch in (0..batch).rev() {
                next_job_id += 1;
                let work_job = JobId::try_new(next_job_id).ok()?;
                if first_work_job.is_none() {
                    first_work_job = Some(work_job);
                }
                apply_cmd(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: work_job,
                    transition: TransitionId::const_new::<3>(),
                    selected_indices: vec![remaining_in_batch],
                })?;
                created_work += 1;
            }
        }
        apply_cmd(Command::SubmitJob { job: first_work_job?, deadline_epoch_ms: None })?;
        Some(state)
    }
}

#[cfg(test)]
mod tests {
    use symbiote_context::ContextId;
    use symbiote_event_log::{CausalDepth, EventId};
    use symbiote_kernel::{
        CapabilityId, Command, CreatedJobSummary, INITIAL_REVISION_ID, JobId, KernelToken,
        ROOT_SCOPE_ID, ScopeInstanceId, SessionId, UnmatchedDataToken,
    };
    use symbiote_petri::{GuardTag, PlaceId, TransitionId};

    use super::test_support::{
        apply_all, build_enlarged_created_state, build_parallel_state, build_ready_work_state,
        guarded_with_sibling, single_atomic_workflow,
    };
    use super::{
        MAX_SELECTED_BATCH, SelectedBatch, SelectedBatchError, SessionDisposition,
        UnmatchedTokenBatch, UnmatchedTokenBatchError, plan_submissions, rank_created_jobs,
        verify_ranked_prefix,
    };
    use crate::domain::{
        AdmissionCount, BlockedCounts, Capacity, CreatedJobCount, DispositionKind,
    };
    use crate::policy::{CapabilityPriorityRanker, CausalFifoRanker, Ranker, SchedulerPolicy};

    fn summary(job_id: u64, capability: u16, depth: u32) -> CreatedJobSummary {
        CreatedJobSummary {
            job_id: JobId::try_new(job_id).unwrap_or(JobId::const_new::<1>()),
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::try_new(capability).unwrap_or(CapabilityId::const_new::<1>()),
            causal_depth: CausalDepth::try_new(depth).unwrap_or(CausalDepth::ZERO),
        }
    }

    struct ReverseCapabilityRanker;

    impl Ranker for ReverseCapabilityRanker {
        type Key = core::cmp::Reverse<CapabilityId>;

        fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
            core::cmp::Reverse(job.capability)
        }
    }

    mod selected_batch {
        use super::*;

        #[test]
        fn validates_non_empty_bounds_uniqueness_and_conversions() {
            assert_eq!(SelectedBatch::try_new(Vec::new()), Err(SelectedBatchError::Empty));
            assert!(SelectedBatchError::Empty.to_string().contains("at least one"));

            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            assert_eq!(
                SelectedBatch::try_new(vec![j1, j1]),
                Err(SelectedBatchError::DuplicateJobId(j1))
            );
            assert!(SelectedBatchError::DuplicateJobId(j1).to_string().contains("duplicate"));

            let oversized: Vec<JobId> = (1u64..=(MAX_SELECTED_BATCH as u64 + 1))
                .filter_map(|raw| JobId::try_new(raw).ok())
                .collect();
            assert_eq!(
                SelectedBatch::try_new(oversized),
                Err(SelectedBatchError::TooMany {
                    count: MAX_SELECTED_BATCH + 1,
                    max: MAX_SELECTED_BATCH,
                })
            );
            assert!(
                SelectedBatchError::TooMany { count: 1025, max: 1024 }
                    .to_string()
                    .contains("exceeds maximum")
            );

            let batch = SelectedBatch::try_new(vec![j2, j1]);
            assert!(batch.is_ok());
            if let Ok(batch) = batch {
                assert_eq!(batch.as_slice(), &[j2, j1]);
                assert_eq!(batch.as_ref(), &[j2, j1]);
                let borrowed: Vec<JobId> = (&batch).into_iter().copied().collect();
                assert_eq!(borrowed, vec![j2, j1]);
                let owned_iter: Vec<JobId> = batch.clone().into_iter().collect();
                assert_eq!(owned_iter, vec![j2, j1]);
                assert_eq!(batch.into_vec(), vec![j2, j1]);
            }
        }
    }

    mod unmatched_token_batch {
        use super::*;

        #[test]
        fn validates_non_empty_slot_uniqueness_and_conversions() {
            assert_eq!(
                UnmatchedTokenBatch::try_new(Vec::new()),
                Err(UnmatchedTokenBatchError::Empty)
            );
            assert!(UnmatchedTokenBatchError::Empty.to_string().contains("at least one"));

            if let Ok(eid) = EventId::try_new(1, 1) {
                let tok0 = UnmatchedDataToken {
                    scope: ROOT_SCOPE_ID,
                    place: PlaceId::const_new::<1>(),
                    token_index: 0,
                    token: KernelToken::new(
                        eid,
                        ContextId::const_new::<1>(),
                        GuardTag::const_new::<1>(),
                    ),
                };
                let tok1 = UnmatchedDataToken { token_index: 1, ..tok0 };
                let dup_err = UnmatchedTokenBatch::try_new(vec![tok0, tok0]);
                assert_eq!(dup_err, Err(UnmatchedTokenBatchError::DuplicateToken(tok0)));
                if let Err(err) = dup_err {
                    assert!(err.to_string().contains("repeats unmatched token"));
                }

                let batch = UnmatchedTokenBatch::try_new(vec![tok0, tok1]);
                assert!(batch.is_ok());
                if let Ok(batch) = batch {
                    assert_eq!(batch.as_slice(), &[tok0, tok1]);
                    assert_eq!(batch.as_ref(), &[tok0, tok1]);
                    let borrowed: Vec<UnmatchedDataToken> = (&batch).into_iter().copied().collect();
                    assert_eq!(borrowed, vec![tok0, tok1]);
                    let owned_iter: Vec<UnmatchedDataToken> = batch.clone().into_iter().collect();
                    assert_eq!(owned_iter, vec![tok0, tok1]);
                    assert_eq!(batch.into_vec(), vec![tok0, tok1]);
                }
            }
        }
    }

    mod session_disposition {
        use super::*;

        mod kind {
            use super::*;

            #[test]
            fn maps_every_variant_to_matching_disposition_kind() {
                let selected_batch = SelectedBatch::try_new(vec![JobId::const_new::<1>()]);
                let blocked_counts = BlockedCounts::try_new(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<2>(),
                );
                let checked = EventId::try_new(1, 1)
                    .ok()
                    .zip(blocked_counts.ok())
                    .zip(selected_batch.ok())
                    .map(|((eid, counts), batch)| {
                        let selected = SessionDisposition::Selected(batch);
                        assert_eq!(selected.kind(), DispositionKind::Selected);
                        let blocked = SessionDisposition::Blocked(counts);
                        assert_eq!(blocked.kind(), DispositionKind::Blocked);
                        let tok = UnmatchedDataToken {
                            scope: ROOT_SCOPE_ID,
                            place: PlaceId::const_new::<1>(),
                            token_index: 0,
                            token: KernelToken::new(
                                eid,
                                ContextId::const_new::<1>(),
                                GuardTag::const_new::<1>(),
                            ),
                        };
                        if let Ok(stuck_batch) = UnmatchedTokenBatch::try_new(vec![tok]) {
                            let stuck = SessionDisposition::Stuck(stuck_batch);
                            assert_eq!(stuck.kind(), DispositionKind::Stuck);
                        }
                    });
                assert_eq!(checked, Some(()));
                assert_eq!(SessionDisposition::Waiting.kind(), DispositionKind::Waiting);
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_for_all_variants_and_rejects_empty_or_duplicate_batches() {
            let blocked = BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<3>(),
            )
            .ok();
            let selected = SelectedBatch::try_new(vec![JobId::const_new::<2>()]).ok();
            let tok = EventId::try_new(1, 1).ok().map(|eid| UnmatchedDataToken {
                scope: ROOT_SCOPE_ID,
                place: PlaceId::const_new::<1>(),
                token_index: 0,
                token: KernelToken::new(
                    eid,
                    ContextId::const_new::<1>(),
                    GuardTag::const_new::<1>(),
                ),
            });
            let stuck = tok.and_then(|t| UnmatchedTokenBatch::try_new(vec![t]).ok());

            let checked = blocked.zip(selected).zip(stuck).map(|((counts, sel), st)| {
                let cases = [
                    SessionDisposition::Selected(sel),
                    SessionDisposition::Blocked(counts),
                    SessionDisposition::Stuck(st),
                    SessionDisposition::Waiting,
                ];
                for case in cases {
                    let round_tripped = serde_json::to_string(&case)
                        .ok()
                        .and_then(|json| serde_json::from_str::<SessionDisposition>(&json).ok());
                    assert_eq!(round_tripped, Some(case));
                }
            });
            assert_eq!(checked, Some(()));

            // Standalone Serde holes from Astra audit must fail closed.
            assert!(serde_json::from_str::<SessionDisposition>(r#"{"Selected":[]}"#).is_err());
            assert!(serde_json::from_str::<SessionDisposition>(r#"{"Selected":[1,1]}"#).is_err());
            assert!(serde_json::from_str::<SessionDisposition>(r#"{"Stuck":[]}"#).is_err());
            if let Some(t) = tok
                && let Ok(dup_wire) = serde_json::to_string(&serde_json::json!({ "Stuck": [t, t] }))
            {
                assert!(serde_json::from_str::<SessionDisposition>(&dup_wire).is_err());
            }
        }
    }

    mod rank_created_jobs {
        use super::*;

        #[test]
        fn returns_empty_vec_for_empty_slice() {
            assert_eq!(rank_created_jobs(&[], &CausalFifoRanker), Vec::new());
        }

        #[test]
        fn breaks_ties_by_causal_depth_then_job_id_regardless_of_input_order() {
            let j1 = summary(10, 5, 2);
            let j2 = summary(4, 2, 1);
            let j3 = summary(2, 9, 1);
            let j4 = summary(7, 1, 2);
            let expected = vec![j3.job_id, j2.job_id, j4.job_id, j1.job_id];

            assert_eq!(rank_created_jobs(&[j1, j2, j3, j4], &CausalFifoRanker), expected);
            assert_eq!(rank_created_jobs(&[j4, j3, j2, j1], &CausalFifoRanker), expected);
            assert_eq!(rank_created_jobs(&[j2, j1, j4, j3], &CausalFifoRanker), expected);
        }

        #[test]
        fn orders_by_ranker_key_before_causal_depth_and_job_id() {
            let j1 = summary(1, 3, 0);
            let j2 = summary(5, 1, 4);
            let j3 = summary(2, 1, 4);
            let j4 = summary(9, 1, 2);

            assert_eq!(
                rank_created_jobs(&[j1, j2, j3, j4], &CapabilityPriorityRanker),
                vec![j4.job_id, j3.job_id, j2.job_id, j1.job_id]
            );
            assert_eq!(
                rank_created_jobs(&[j1, j2, j3, j4], &ReverseCapabilityRanker),
                vec![j1.job_id, j4.job_id, j3.job_id, j2.job_id]
            );
        }

        #[test]
        fn preserves_all_six_jobs_without_truncation() {
            let jobs = [
                summary(6, 3, 2),
                summary(5, 1, 2),
                summary(4, 4, 1),
                summary(3, 2, 1),
                summary(2, 5, 0),
                summary(1, 2, 0),
            ];
            assert_eq!(
                rank_created_jobs(&jobs, &CausalFifoRanker),
                vec![
                    jobs[5].job_id,
                    jobs[4].job_id,
                    jobs[3].job_id,
                    jobs[2].job_id,
                    jobs[1].job_id,
                    jobs[0].job_id,
                ]
            );
            assert_eq!(
                rank_created_jobs(&jobs, &CapabilityPriorityRanker),
                vec![
                    jobs[1].job_id,
                    jobs[5].job_id,
                    jobs[3].job_id,
                    jobs[0].job_id,
                    jobs[2].job_id,
                    jobs[4].job_id,
                ]
            );
        }
    }

    mod plan_submissions {
        use super::*;

        #[test]
        fn selects_ranked_prefix_and_blocks_at_capacity() {
            let checked = build_parallel_state(3, 0)
                .zip(build_parallel_state(3, 1))
                .zip(build_parallel_state(3, 2))
                .map(|((zero_admitted, one_admitted), two_admitted)| {
                    let fifo_cap2 =
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                    assert_eq!(
                        Ok(plan_submissions(&zero_admitted.view(), &fifo_cap2)),
                        SelectedBatch::try_new(vec![
                            JobId::const_new::<2>(),
                            JobId::const_new::<3>(),
                        ])
                        .map(SessionDisposition::Selected)
                    );

                    // Branch capabilities are descending: J2=cap 4, J3=cap 3, J4=cap 2.
                    let cap_prio_2 =
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                    assert_eq!(
                        Ok(plan_submissions(&zero_admitted.view(), &cap_prio_2)),
                        SelectedBatch::try_new(vec![
                            JobId::const_new::<4>(),
                            JobId::const_new::<3>(),
                        ])
                        .map(SessionDisposition::Selected)
                    );
                    assert_eq!(
                        Ok(plan_submissions(&one_admitted.view(), &cap_prio_2)),
                        SelectedBatch::try_new(vec![JobId::const_new::<4>()])
                            .map(SessionDisposition::Selected)
                    );
                    assert_eq!(
                        Ok(plan_submissions(&two_admitted.view(), &cap_prio_2)),
                        BlockedCounts::try_new(
                            AdmissionCount::const_new::<2>(),
                            CreatedJobCount::const_new::<1>(),
                        )
                        .map(SessionDisposition::Blocked)
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn classifies_unstarted_as_waiting_and_unmatched_as_stuck() {
            let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
            let checked = build_ready_work_state(0).zip(build_ready_work_state(1)).map(
                |(empty, stuck_state)| {
                    assert_eq!(
                        plan_submissions(&empty.view(), &policy),
                        SessionDisposition::Waiting
                    );
                    let disp = plan_submissions(&stuck_state.view(), &policy);
                    assert_eq!(disp.kind(), DispositionKind::Stuck);
                    assert!(matches!(disp, SessionDisposition::Stuck(tokens) if tokens.len() == 1));
                },
            );
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn suppresses_stuck_when_atomic_transition_or_expansion_is_ready() {
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
            let base_cmds = |workflow| {
                vec![
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<1>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    },
                ]
            };

            let checked = guarded_with_sibling(false)
                .zip(single_atomic_workflow(CapabilityId::const_new::<8>(), None))
                .and_then(|(wf, exp)| {
                    let mut exp_cmds = base_cmds(wf.clone());
                    exp_cmds.extend([
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<2>(),
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: JobId::const_new::<2>(),
                            deadline_epoch_ms: None,
                        },
                        Command::MarkRunning { job: JobId::const_new::<2>() },
                        Command::ReportSuccess {
                            job: JobId::const_new::<2>(),
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: Some(exp),
                        },
                    ]);
                    apply_all(base_cmds(wf)).zip(apply_all(exp_cmds))
                })
                .map(|(ready_atomic, pending_exp)| {
                    assert_eq!(ready_atomic.view().unmatched_guarded_tokens().len(), 1);
                    assert_eq!(ready_atomic.view().ready_atomic_transitions().len(), 1);
                    assert_eq!(
                        plan_submissions(&ready_atomic.view(), &policy),
                        SessionDisposition::Waiting
                    );

                    assert_eq!(pending_exp.view().unmatched_guarded_tokens().len(), 1);
                    assert_eq!(pending_exp.view().ready_atomic_transitions().len(), 0);
                    assert_eq!(pending_exp.view().ready_composite_entries().len(), 0);
                    assert_eq!(pending_exp.view().ready_composite_exits().len(), 0);
                    assert_eq!(pending_exp.view().pending_expansions().len(), 1);
                    assert_eq!(
                        plan_submissions(&pending_exp.view(), &policy),
                        SessionDisposition::Waiting
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn suppresses_stuck_when_composite_entry_or_exit_is_ready() {
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
            let child_scope = ScopeInstanceId::const_new::<2>();
            let base_cmds = |workflow| {
                vec![
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<1>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    },
                ]
            };

            let checked = guarded_with_sibling(true)
                .and_then(|wf| {
                    let mut exit_cmds = base_cmds(wf.clone());
                    exit_cmds.extend([
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope,
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        },
                        Command::CreateJob {
                            scope: child_scope,
                            job: JobId::const_new::<2>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: JobId::const_new::<2>(),
                            deadline_epoch_ms: None,
                        },
                        Command::MarkRunning { job: JobId::const_new::<2>() },
                        Command::ReportSuccess {
                            job: JobId::const_new::<2>(),
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        },
                    ]);
                    apply_all(base_cmds(wf)).zip(apply_all(exit_cmds))
                })
                .map(|(ready_entry, ready_exit)| {
                    assert_eq!(ready_entry.view().unmatched_guarded_tokens().len(), 1);
                    assert_eq!(ready_entry.view().ready_atomic_transitions().len(), 0);
                    assert_eq!(ready_entry.view().ready_composite_entries().len(), 1);
                    assert_eq!(
                        plan_submissions(&ready_entry.view(), &policy),
                        SessionDisposition::Waiting
                    );

                    assert_eq!(ready_exit.view().unmatched_guarded_tokens().len(), 1);
                    assert_eq!(ready_exit.view().ready_atomic_transitions().len(), 0);
                    assert_eq!(ready_exit.view().ready_composite_entries().len(), 0);
                    assert_eq!(ready_exit.view().ready_composite_exits().len(), 1);
                    assert_eq!(
                        plan_submissions(&ready_exit.view(), &policy),
                        SessionDisposition::Waiting
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn preserves_exact_blocked_counts_above_65536_on_enlarged_event_log() {
            let checked = build_enlarged_created_state(65_538).map(|state| {
                let policy = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
                let disposition = plan_submissions(&state.view(), &policy);
                assert!(matches!(
                    disposition,
                    SessionDisposition::Blocked(counts)
                        if counts.admitted().as_usize() == 1
                            && counts.queued().as_usize() == 65_537
                ));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod verify_ranked_prefix {
        use super::*;

        #[test]
        fn accepts_valid_prefixes_and_rejects_skips_reorders_duplicates_and_overflow() {
            let checked = build_parallel_state(3, 0).zip(build_parallel_state(3, 2)).map(
                |(zero_admitted, two_admitted)| {
                    // Under CapabilityPriorityRanker, ranked order is [J4, J3, J2].
                    let cap2 =
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                    let view = zero_admitted.view();
                    let j2 = JobId::const_new::<2>();
                    let j3 = JobId::const_new::<3>();
                    let j4 = JobId::const_new::<4>();
                    let unknown = JobId::const_new::<99>();

                    // Valid prefixes within capacity 2.
                    assert!(verify_ranked_prefix(&view, &cap2, &[]));
                    assert!(verify_ranked_prefix(&view, &cap2, &[j4]));
                    assert!(verify_ranked_prefix(&view, &cap2, &[j4, j3]));

                    // Over capacity (len 3 > cap 2).
                    assert!(!verify_ranked_prefix(&view, &cap2, &[j4, j3, j2]));
                    // Skips highest-ranked J4.
                    assert!(!verify_ranked_prefix(&view, &cap2, &[j3]));
                    assert!(!verify_ranked_prefix(&view, &cap2, &[j4, j2]));
                    // Reordered batch.
                    assert!(!verify_ranked_prefix(&view, &cap2, &[j3, j4]));
                    // Duplicate JobId.
                    assert!(!verify_ranked_prefix(&view, &cap2, &[j4, j4]));
                    // Unknown JobId.
                    assert!(!verify_ranked_prefix(&view, &cap2, &[unknown]));

                    // Exhausted capacity (admitted = 2, cap = 2) allows only empty batch.
                    let full_view = two_admitted.view();
                    assert!(verify_ranked_prefix(&full_view, &cap2, &[]));
                    assert!(!verify_ranked_prefix(&full_view, &cap2, &[j4]));
                },
            );
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use symbiote_context::ContextId;
    use symbiote_event_log::{CausalDepth, EventId};
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, KernelToken, ROOT_SCOPE_ID,
        UnmatchedDataToken,
    };
    use symbiote_petri::{GuardTag, PlaceId, TransitionId};

    use super::test_support::{build_parallel_state, build_ready_work_state};
    use super::{
        MAX_SELECTED_BATCH, SelectedBatch, SelectedBatchError, SessionDisposition,
        UnmatchedTokenBatch, UnmatchedTokenBatchError, plan_submissions, rank_created_jobs,
        verify_ranked_prefix,
    };
    use crate::domain::{
        AdmissionCount, BlockedCounts, Capacity, CreatedJobCount, DispositionKind,
    };
    use crate::policy::{CapabilityPriorityRanker, CausalFifoRanker, SchedulerPolicy};
    use crate::proofs::selected_count;

    mod selected_batch {
        use std::collections::BTreeSet;

        use super::*;

        proptest! {
            #[test]
            fn accepts_iff_non_empty_within_cap_and_unique(
                raw_ids in prop::collection::vec(1u64..=32, 0..=16),
            ) {
                let jobs: Vec<JobId> =
                    raw_ids.iter().filter_map(|&id| JobId::try_new(id).ok()).collect();
                let mut seen = BTreeSet::new();
                let all_unique = jobs.iter().all(|&id| seen.insert(id));
                let res = SelectedBatch::try_new(jobs.clone());
                if jobs.is_empty() {
                    prop_assert_eq!(res, Err(SelectedBatchError::Empty));
                } else if !all_unique {
                    prop_assert!(matches!(res, Err(SelectedBatchError::DuplicateJobId(_))));
                } else {
                    prop_assert_eq!(res.as_ref().map(SelectedBatch::as_slice), Ok(jobs.as_slice()));
                }
            }

            #[test]
            fn rejects_counts_above_max_selected_batch(extra in 1usize..=8) {
                let jobs: Vec<JobId> = (1u64..=(MAX_SELECTED_BATCH + extra) as u64)
                    .filter_map(|id| JobId::try_new(id).ok())
                    .collect();
                prop_assert_eq!(
                    SelectedBatch::try_new(jobs),
                    Err(SelectedBatchError::TooMany {
                        count: MAX_SELECTED_BATCH + extra,
                        max: MAX_SELECTED_BATCH,
                    })
                );
            }
        }
    }

    mod unmatched_token_batch {
        use std::collections::BTreeSet;

        use super::*;

        proptest! {
            #[test]
            fn accepts_iff_non_empty_and_slot_unique(
                indices in prop::collection::vec(0usize..=8, 0..=8),
            ) {
                if let Ok(eid) = EventId::try_new(1, 1) {
                    let tokens: Vec<UnmatchedDataToken> = indices
                        .iter()
                        .map(|&token_index| UnmatchedDataToken {
                            scope: ROOT_SCOPE_ID,
                            place: PlaceId::const_new::<1>(),
                            token_index,
                            token: KernelToken::new(
                                eid,
                                ContextId::const_new::<1>(),
                                GuardTag::const_new::<1>(),
                            ),
                        })
                        .collect();
                    let mut seen = BTreeSet::new();
                    let all_unique =
                        tokens.iter().all(|t| seen.insert((t.scope, t.place, t.token_index)));
                    let res = UnmatchedTokenBatch::try_new(tokens.clone());
                    if tokens.is_empty() {
                        prop_assert_eq!(res, Err(UnmatchedTokenBatchError::Empty));
                    } else if !all_unique {
                        prop_assert!(matches!(res, Err(UnmatchedTokenBatchError::DuplicateToken(_))));
                    } else {
                        prop_assert_eq!(
                            res.as_ref().map(UnmatchedTokenBatch::as_slice),
                            Ok(tokens.as_slice())
                        );
                    }
                }
            }
        }
    }

    mod session_disposition {
        use super::*;

        mod kind {
            use super::*;

            proptest! {
                #[test]
                fn matches_variant_discriminant(
                    variant in 0u8..4,
                    admitted in 1usize..=16,
                    queued in 0usize..=16,
                ) {
                    let counts = AdmissionCount::try_new(admitted)
                        .ok()
                        .zip(CreatedJobCount::try_new(queued).ok())
                        .and_then(|(a, q)| BlockedCounts::try_new(a, q).ok());
                    let disp = match variant {
                        0 => SelectedBatch::try_new(vec![JobId::const_new::<1>()])
                            .map_or(SessionDisposition::Waiting, SessionDisposition::Selected),
                        1 => match counts {
                            Some(c) => SessionDisposition::Blocked(c),
                            None => SessionDisposition::Waiting,
                        },
                        2 => EventId::try_new(1, 1)
                            .ok()
                            .and_then(|eid| {
                                UnmatchedTokenBatch::try_new(vec![UnmatchedDataToken {
                                    scope: ROOT_SCOPE_ID,
                                    place: PlaceId::const_new::<1>(),
                                    token_index: 0,
                                    token: KernelToken::new(
                                        eid,
                                        ContextId::const_new::<1>(),
                                        GuardTag::const_new::<1>(),
                                    ),
                                }])
                                .ok()
                            })
                            .map_or(SessionDisposition::Waiting, SessionDisposition::Stuck),
                        _ => SessionDisposition::Waiting,
                    };
                    let expected = match &disp {
                        SessionDisposition::Selected(_) => DispositionKind::Selected,
                        SessionDisposition::Blocked(_) => DispositionKind::Blocked,
                        SessionDisposition::Stuck(_) => DispositionKind::Stuck,
                        SessionDisposition::Waiting => DispositionKind::Waiting,
                    };
                    prop_assert_eq!(disp.kind(), expected);
                }
            }
        }
    }

    mod rank_created_jobs {
        use super::*;

        proptest! {
            #[test]
            fn is_permutation_invariant_and_strictly_ordered(
                entries in prop::collection::vec((1u16..=4, 0u32..=4), 0..=12),
                rotation in 0usize..=12,
            ) {
                let mut summaries = Vec::with_capacity(entries.len());
                let mut by_id = BTreeMap::new();
                for (idx, (cap_raw, depth_raw)) in entries.into_iter().enumerate() {
                    let job_raw = (idx as u64) + 1;
                    let built = JobId::try_new(job_raw)
                        .ok()
                        .zip(CapabilityId::try_new(cap_raw).ok())
                        .zip(CausalDepth::try_new(depth_raw).ok())
                        .map(|((job_id, capability), causal_depth)| CreatedJobSummary {
                            job_id,
                            scope: ROOT_SCOPE_ID,
                            revision: INITIAL_REVISION_ID,
                            transition: TransitionId::const_new::<1>(),
                            capability,
                            causal_depth,
                        });
                    let inserted = built.map(|summary| {
                        let _ = by_id.insert(summary.job_id, summary);
                        summaries.push(summary);
                    });
                    prop_assert_eq!(inserted, Some(()));
                }

                let mut reversed = summaries.clone();
                reversed.reverse();
                let mut rotated = summaries.clone();
                if !rotated.is_empty() {
                    let shift = rotation % rotated.len();
                    rotated.rotate_left(shift);
                }

                let mut expected_multiset: Vec<JobId> =
                    summaries.iter().map(|summary| summary.job_id).collect();
                expected_multiset.sort();

                let fifo_a = rank_created_jobs(&summaries, &CausalFifoRanker);
                let fifo_b = rank_created_jobs(&reversed, &CausalFifoRanker);
                let fifo_c = rank_created_jobs(&rotated, &CausalFifoRanker);
                prop_assert_eq!(&fifo_a, &fifo_b);
                prop_assert_eq!(&fifo_a, &fifo_c);
                let mut fifo_multiset = fifo_a.clone();
                fifo_multiset.sort();
                prop_assert_eq!(&fifo_multiset, &expected_multiset);
                for pair in fifo_a.windows(2) {
                    let ordered =
                        by_id.get(&pair[0]).zip(by_id.get(&pair[1])).is_some_and(|(lhs, rhs)| {
                            (lhs.causal_depth, lhs.job_id) < (rhs.causal_depth, rhs.job_id)
                        });
                    prop_assert!(ordered);
                }

                let cap_a = rank_created_jobs(&summaries, &CapabilityPriorityRanker);
                let cap_b = rank_created_jobs(&reversed, &CapabilityPriorityRanker);
                let cap_c = rank_created_jobs(&rotated, &CapabilityPriorityRanker);
                prop_assert_eq!(&cap_a, &cap_b);
                prop_assert_eq!(&cap_a, &cap_c);
                let mut cap_multiset = cap_a.clone();
                cap_multiset.sort();
                prop_assert_eq!(&cap_multiset, &expected_multiset);
                for pair in cap_a.windows(2) {
                    let ordered =
                        by_id.get(&pair[0]).zip(by_id.get(&pair[1])).is_some_and(|(lhs, rhs)| {
                            (lhs.capability, lhs.causal_depth, lhs.job_id)
                                < (rhs.capability, rhs.causal_depth, rhs.job_id)
                        });
                    prop_assert!(ordered);
                }
            }
        }
    }

    mod plan_submissions {
        use super::*;

        proptest! {
            #[test]
            fn enforces_capacity_and_four_state_disposition_across_scenarios(
                branches in 1usize..=5,
                submit_count in 0usize..=5,
                cap_raw in 1usize..=6,
                use_cap_ranker in any::<bool>(),
            ) {
                let checked = build_parallel_state(branches, submit_count)
                    .zip(Capacity::try_new(cap_raw).ok())
                    .map(|(state, cap)| {
                        let view = state.view();
                        let created = view.created_jobs();
                        let admitted = view.admission_count();
                        let expected_selected = selected_count(
                            cap,
                            AdmissionCount::try_new(admitted)
                                .unwrap_or(AdmissionCount::const_new::<2_147_483_647>()),
                            CreatedJobCount::try_new(created.len())
                                .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>()),
                        );

                        let disp = if use_cap_ranker {
                            let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                            let out = plan_submissions(&view, &policy);
                            if expected_selected > 0 {
                                let mut ranked =
                                    rank_created_jobs(&created, &CapabilityPriorityRanker);
                                ranked.truncate(expected_selected);
                                assert_eq!(
                                    Ok(&out),
                                    SelectedBatch::try_new(ranked)
                                        .map(SessionDisposition::Selected)
                                        .as_ref()
                                );
                            }
                            out
                        } else {
                            let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                            let out = plan_submissions(&view, &policy);
                            if expected_selected > 0 {
                                let mut ranked = rank_created_jobs(&created, &CausalFifoRanker);
                                ranked.truncate(expected_selected);
                                assert_eq!(
                                    Ok(&out),
                                    SelectedBatch::try_new(ranked)
                                        .map(SessionDisposition::Selected)
                                        .as_ref()
                                );
                            }
                            out
                        };

                        if expected_selected == 0 {
                            let expected = AdmissionCount::try_new(admitted)
                                .ok()
                                .zip(CreatedJobCount::try_new(created.len()).ok())
                                .and_then(|(a, q)| BlockedCounts::try_new(a, q).ok())
                                .map(SessionDisposition::Blocked);
                            assert_eq!(Some(disp), expected);
                        }
                    });
                prop_assert_eq!(checked, Some(()));
            }

            #[test]
            fn distinguishes_stuck_from_waiting_with_ready_work_variants(
                mode in 0u8..6,
                cap_raw in 1usize..=8,
            ) {
                let checked = build_ready_work_state(mode)
                    .zip(Capacity::try_new(cap_raw).ok())
                    .map(|(state, cap)| {
                        let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                        let disp = plan_submissions(&state.view(), &policy);
                        if mode == 1 {
                            assert_eq!(disp.kind(), DispositionKind::Stuck);
                        } else {
                            assert_eq!(disp, SessionDisposition::Waiting);
                        }
                    });
                prop_assert_eq!(checked, Some(()));
            }
        }
    }

    mod verify_ranked_prefix {
        use super::*;

        proptest! {
            #[test]
            fn accepts_every_bounded_prefix_and_rejects_violations(
                branches in 1usize..=5,
                submit_count in 0usize..=5,
                cap_raw in 1usize..=6,
                use_cap_ranker in any::<bool>(),
            ) {
                let checked = build_parallel_state(branches, submit_count)
                    .zip(Capacity::try_new(cap_raw).ok())
                    .map(|(state, cap)| {
                        let view = state.view();
                        let created = view.created_jobs();
                        let max_batch = selected_count(
                            cap,
                            AdmissionCount::try_new(view.admission_count())
                                .unwrap_or(AdmissionCount::const_new::<2_147_483_647>()),
                            CreatedJobCount::try_new(created.len())
                                .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>()),
                        );
                        let check_with = |ranked: Vec<JobId>,
                                          verify: &dyn Fn(&[JobId]) -> bool| {
                            for len in 0..=max_batch {
                                assert!(verify(&ranked[..len]));
                            }
                            if ranked.len() > max_batch {
                                assert!(!verify(&ranked[..=max_batch]));
                            }
                            if ranked.len() >= 2 && max_batch >= 1 {
                                assert!(!verify(&[ranked[1]]));
                            }
                            if max_batch >= 2 {
                                assert!(!verify(&[ranked[1], ranked[0]]));
                                assert!(!verify(&[ranked[0], ranked[0]]));
                            }
                            assert!(!verify(&[JobId::const_new::<999>()]));
                        };

                        if use_cap_ranker {
                            let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                            let ranked = rank_created_jobs(&created, &CapabilityPriorityRanker);
                            check_with(ranked, &|batch| verify_ranked_prefix(&view, &policy, batch));
                        } else {
                            let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                            let ranked = rank_created_jobs(&created, &CausalFifoRanker);
                            check_with(ranked, &|batch| verify_ranked_prefix(&view, &policy, batch));
                        }
                    });
                prop_assert_eq!(checked, Some(()));
            }
        }
    }
}
