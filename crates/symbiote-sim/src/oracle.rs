//! Step-level `InvariantOracle` and randomized causal replay-confluence verifier.

use core::fmt;
use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_context::{ContextItemBytes, ContextStore};
use symbiote_event_log::{Accepted, CausalRecord, EventId};
use symbiote_kernel::{
    CapabilityId, CreatedJobSummary, ExecutionState, ExecutionView, Fact, JobId, JobRecord,
    KernelError, KernelToken, ReadyTransition, RetrySafetyEvidence, RevisionId, ScopeInstanceId,
    ScopeRollup, SessionId, SpliceAdmissibility, UnmatchedDataToken,
};
use symbiote_petri::{GuardTag, Marking, WorkflowNet};
use symbiote_runtime::{EventLogSnapshot, EventLogStore, StoreError};
use symbiote_scheduler::{Capacity, Ranker, SchedulerPolicy, verify_ranked_prefix};

use crate::rng::{SimRng, SimSeed};

/// Typed invariant violation returned by [`InvariantOracle`] checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleError {
    /// Admitted `Job` count exceeded configured scheduler [`Capacity`].
    CapacityExceeded {
        /// Observed admitted `Job` count.
        admitted: usize,
        /// Configured scheduler [`Capacity`].
        capacity: Capacity,
    },
    /// An [`EventId`] appeared in both accepted and rejected sets.
    AcceptedRejectedOverlap(EventId),
    /// Replaying accepted `Fact`s through [`ExecutionState::replay`] failed.
    ReplayFailed(KernelError),
    /// Two derived [`StateFingerprint`] snapshots disagreed on a confluence field.
    StateMismatch {
        /// Name of the first differing observable field.
        field: &'static str,
    },
    /// Loading an [`EventLogSnapshot`] from [`EventLogStore`] failed.
    StoreLoadFailed(StoreError),
    /// Persisted [`EventLogSnapshot`] diverged from the live [`ExecutionView`] event log.
    StoreSnapshotMismatch {
        /// Description of the differing store-parity surface (`accepted`, `rejected`, or `rejected_duplicates`).
        detail: &'static str,
    },
    /// Submitted `JobId` batch violated [`symbiote_scheduler::verify_ranked_prefix`].
    RankedPrefixViolation {
        /// Submitted `JobId` batch that failed ranked-prefix verification.
        submitted: Vec<JobId>,
    },
}

impl fmt::Display for OracleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityExceeded { admitted, capacity } => {
                write!(f, "admitted job count {admitted} exceeded capacity {}", capacity.as_usize())
            }
            Self::AcceptedRejectedOverlap(id) => {
                write!(f, "event id {id} appears in both accepted and rejected sets")
            }
            Self::ReplayFailed(err) => write!(f, "replay verification failed: {err}"),
            Self::StateMismatch { field } => {
                write!(f, "state fingerprint mismatch on field `{field}`")
            }
            Self::StoreLoadFailed(err) => {
                write!(f, "event log store snapshot load failed: {err}")
            }
            Self::StoreSnapshotMismatch { detail } => {
                write!(f, "event log store snapshot diverged from live state on `{detail}`")
            }
            Self::RankedPrefixViolation { submitted } => {
                write!(f, "submitted batch {submitted:?} violated ranked-prefix admission contract")
            }
        }
    }
}

impl core::error::Error for OracleError {}

/// Raw `(RevisionId, WorkflowNet)` entries captured from [`ExecutionView::scope_continuations`].
pub type ScopeContinuationWorkflows = Vec<(RevisionId, WorkflowNet<CapabilityId, GuardTag>)>;

/// Raw `(RevisionId, Marking)` entries captured from [`ExecutionView::scope_continuation_marking`].
pub type ScopeContinuationMarkings = Vec<(RevisionId, Marking<KernelToken>)>;

/// Exhaustive arrival-order-invariant projection derived from an [`ExecutionView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFingerprint {
    /// Active [`SessionId`], or `None` before `StartSession`.
    pub session_id: Option<SessionId>,
    /// Active admitted `Job` count (`Submitted`, `Running`, `InDoubt`, `CancelObserved`).
    pub admission_count: usize,
    /// Whether at least one `Token` reached the root `WorkflowNet`'s `exit` place.
    pub is_root_exited: bool,
    /// Raw root `exit` tokens as returned directly by [`ExecutionView::root_exit_tokens`].
    pub root_exit_tokens: Vec<KernelToken>,
    /// Hierarchical [`ScopeRollup`] entries in ascending `ScopeInstanceId` order.
    pub scope_rollup: Vec<ScopeRollup>,
    /// All `Created` `Job` summaries in ascending `JobId` order.
    pub created_jobs: Vec<CreatedJobSummary>,
    /// Enabled atomic `Transition`s across active scopes with concrete indices.
    pub ready_atomic_transitions: Vec<ReadyTransition>,
    /// Enabled composite `Transition`s across active scopes ready for `EnterComposite`.
    pub ready_composite_entries: Vec<ReadyTransition>,
    /// Child scopes awaiting output return that hold a `Token` on `exit`.
    pub ready_composite_exits: Vec<(ScopeInstanceId, usize)>,
    /// Pending `(ScopeInstanceId, EventId)` expansions paired with their current admissibility.
    pub pending_expansions: Vec<(ScopeInstanceId, EventId, Option<SpliceAdmissibility>)>,
    /// Guarded data tokens unmatched by every outgoing arc guard.
    pub unmatched_guarded_tokens: Vec<UnmatchedDataToken>,
    /// Current canonical [`Marking`] per materialized `ScopeInstanceId`.
    pub scope_markings: BTreeMap<ScopeInstanceId, Marking<KernelToken>>,
    /// Current active [`WorkflowNet`] per materialized `ScopeInstanceId`.
    pub scope_workflows: BTreeMap<ScopeInstanceId, WorkflowNet<CapabilityId, GuardTag>>,
    /// Active isolated sibling-splice continuation `WorkflowNet`s per materialized
    /// `ScopeInstanceId`, preserving raw [`ExecutionView::scope_continuations`] order.
    pub scope_continuations: BTreeMap<ScopeInstanceId, ScopeContinuationWorkflows>,
    /// Current canonical [`Marking`] per active isolated continuation per materialized
    /// `ScopeInstanceId`, preserving raw [`ExecutionView::scope_continuations`] order.
    pub scope_continuation_markings: BTreeMap<ScopeInstanceId, ScopeContinuationMarkings>,
    /// Derived [`JobRecord`] per materialized `JobId`.
    pub jobs: BTreeMap<JobId, JobRecord>,
    /// Recorded late-notification `EventId`s per `JobId` as exposed by [`ExecutionView::late_notifications`].
    pub late_notifications: BTreeMap<JobId, Vec<EventId>>,
    /// Recorded retry-safety evidence per `JobId` (`EventId -> RetrySafetyEvidence`)
    /// governing which `EventId`s authorize `Command::RetryJob`.
    pub retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
}

impl StateFingerprint {
    /// Capture the exhaustive canonical [`StateFingerprint`] from a read-only [`ExecutionView`].
    #[must_use]
    pub fn from_view(view: &ExecutionView<'_>) -> Self {
        let scope_rollup = view.scope_rollup();
        let mut scope_markings = BTreeMap::new();
        let mut scope_workflows = BTreeMap::new();
        let mut scope_continuations = BTreeMap::new();
        let mut scope_continuation_markings = BTreeMap::new();
        for rollup in &scope_rollup {
            if let Some(marking) = view.scope_marking(rollup.scope_id) {
                drop(scope_markings.insert(rollup.scope_id, marking.clone()));
            }
            if let Some(workflow) = view.scope_workflow(rollup.scope_id) {
                drop(scope_workflows.insert(rollup.scope_id, workflow.clone()));
            }
            let raw_conts = view.scope_continuations(rollup.scope_id);
            if !raw_conts.is_empty() {
                let cont_workflows: Vec<(RevisionId, WorkflowNet<CapabilityId, GuardTag>)> =
                    raw_conts.iter().map(|&(rev, wf)| (rev, wf.clone())).collect();
                let cont_markings: Vec<(RevisionId, Marking<KernelToken>)> = raw_conts
                    .into_iter()
                    .filter_map(|(rev, _)| {
                        view.scope_continuation_marking(rollup.scope_id, rev)
                            .map(|marking| (rev, marking.clone()))
                    })
                    .collect();
                drop(scope_continuations.insert(rollup.scope_id, cont_workflows));
                drop(scope_continuation_markings.insert(rollup.scope_id, cont_markings));
            }
        }
        let pending_expansions = view
            .pending_expansions()
            .into_iter()
            .map(|(scope, event_id)| {
                (scope, event_id, view.pending_splice_admissibility(scope, event_id))
            })
            .collect();
        let mut jobs = BTreeMap::new();
        let mut late_notifications = BTreeMap::new();
        let mut retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>> =
            BTreeMap::new();
        for event in view.event_log().accepted() {
            match event.payload() {
                Fact::JobCreated { job, .. } | Fact::JobRetried { replacement: job, .. } => {
                    if let Some(record) = view.job(*job) {
                        drop(jobs.insert(*job, record.clone()));
                    }
                }
                Fact::LateNotificationRecorded { job, .. } => {
                    drop(late_notifications.insert(*job, view.late_notifications(*job).to_vec()));
                }
                Fact::RetryEvidenceRecorded { job, evidence, .. } => {
                    let _ = retry_evidence_events
                        .entry(*job)
                        .or_default()
                        .insert(event.id(), *evidence);
                }
                _ => {}
            }
        }
        Self {
            session_id: view.session_id(),
            admission_count: view.admission_count(),
            is_root_exited: view.is_root_exited(),
            root_exit_tokens: view.root_exit_tokens(),
            scope_rollup,
            created_jobs: view.created_jobs(),
            ready_atomic_transitions: view.ready_atomic_transitions(),
            ready_composite_entries: view.ready_composite_entries(),
            ready_composite_exits: view.ready_composite_exits(),
            pending_expansions,
            unmatched_guarded_tokens: view.unmatched_guarded_tokens(),
            scope_markings,
            scope_workflows,
            scope_continuations,
            scope_continuation_markings,
            jobs,
            late_notifications,
            retry_evidence_events,
        }
    }
}

/// Summary produced by [`verify_replay_confluence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfluenceReport {
    /// Seed used to drive randomized Kahn topological linearizations.
    pub seed: SimSeed,
    /// Number of valid causal linearizations replayed and matched against baseline.
    pub trials_passed: usize,
    /// Number of accepted `Fact`s present in the checked [`EventLogSnapshot`].
    pub accepted_events: usize,
    /// Count of distinct event linearizations explored across all trials.
    pub distinct_linearizations: usize,
    /// Shared [`StateFingerprint`] matched identically by every replayed linearization.
    pub fingerprint: StateFingerprint,
}

/// Namespace for step-level invariant checks and causal replay-confluence verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InvariantOracle;

impl InvariantOracle {
    /// Verify step-level admission capacity, `EventLog` disjointness, and replay parity.
    ///
    /// # Errors
    ///
    /// Returns [`OracleError`] if any invariant check fails.
    pub fn check_step_invariants(
        view: &ExecutionView<'_>,
        capacity: Capacity,
    ) -> Result<(), OracleError> {
        check_step_invariants(view, capacity)
    }

    /// Verify step-level admission capacity, `EventLog` disjointness, `ContextStore`
    /// bijection, and full context-verified `ExecutionState::replay_with_contexts` parity.
    ///
    /// # Errors
    ///
    /// Returns [`OracleError`] if any invariant or context-verified replay check fails.
    pub fn check_step_invariants_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        view: &ExecutionView<'_>,
        contexts: &ContextStore<Item>,
        capacity: Capacity,
    ) -> Result<(), OracleError> {
        check_step_invariants_with_contexts(view, contexts, capacity)
    }

    /// Verify `EventLogStore` snapshot parity against the live [`ExecutionView`].
    ///
    /// # Errors
    ///
    /// Returns [`OracleError::StoreLoadFailed`] if snapshot loading fails, or
    /// [`OracleError::StoreSnapshotMismatch`] if persisted events diverge from `view`.
    pub fn check_store_parity(
        view: &ExecutionView<'_>,
        store: &impl EventLogStore,
    ) -> Result<(), OracleError> {
        check_store_parity(view, store)
    }

    /// Verify that `submitted_batch` obeys [`symbiote_scheduler::verify_ranked_prefix`]
    /// against `pre_view` and `policy`.
    ///
    /// # Errors
    ///
    /// Returns [`OracleError::RankedPrefixViolation`] if `submitted_batch` exceeds
    /// remaining capacity or is not an exact prefix of the ranked `Created` queue.
    pub fn check_ranked_prefix<R: Ranker>(
        pre_view: &ExecutionView<'_>,
        policy: &SchedulerPolicy<R>,
        submitted_batch: &[JobId],
    ) -> Result<(), OracleError> {
        check_ranked_prefix(pre_view, policy, submitted_batch)
    }

    /// Verify that when the latest accepted event in `view` is [`Fact::JobSubmitted`],
    /// the submitted `JobId` obeyed [`symbiote_scheduler::verify_ranked_prefix`]
    /// against the immediately preceding event-log state and `policy`.
    ///
    /// # Errors
    ///
    /// Returns [`OracleError::ReplayFailed`] if replaying the preceding prefix fails,
    /// or [`OracleError::RankedPrefixViolation`] if the submission broke rank order
    /// or capacity bounds.
    pub fn check_last_submission_ranked_prefix<R: Ranker>(
        view: &ExecutionView<'_>,
        policy: &SchedulerPolicy<R>,
    ) -> Result<(), OracleError> {
        check_last_submission_ranked_prefix(view, policy)
    }

    /// Verify that `trials` random valid causal linearizations of `snapshot.accepted`
    /// replay to an identical [`StateFingerprint`].
    ///
    /// # Errors
    ///
    /// Returns [`OracleError`] if the snapshot has overlapping accepted/rejected IDs,
    /// fails replay, or produces a differing [`StateFingerprint`].
    pub fn verify_replay_confluence(
        snapshot: &EventLogSnapshot,
        seed: u64,
        trials: usize,
    ) -> Result<ConfluenceReport, OracleError> {
        verify_replay_confluence(snapshot, seed, trials)
    }

    /// Verify that `trials` random valid causal linearizations of `snapshot.accepted`
    /// replay via [`ExecutionState::replay_with_contexts`] against `contexts` to an
    /// identical [`StateFingerprint`].
    ///
    /// # Errors
    ///
    /// Returns [`OracleError`] if the snapshot has overlapping accepted/rejected IDs,
    /// fails context-verified replay, or produces a differing [`StateFingerprint`].
    pub fn verify_replay_confluence_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        snapshot: &EventLogSnapshot,
        contexts: &ContextStore<Item>,
        seed: u64,
        trials: usize,
    ) -> Result<ConfluenceReport, OracleError> {
        verify_replay_confluence_with_contexts(snapshot, contexts, seed, trials)
    }
}

/// Verify that `accepted` and `rejected` `EventId` slices are strictly disjoint.
///
/// # Errors
///
/// Returns [`OracleError::AcceptedRejectedOverlap`] on the first overlapping [`EventId`].
pub fn check_disjoint_event_ids(
    accepted: &[EventId],
    rejected: &[EventId],
) -> Result<(), OracleError> {
    let accepted_set: BTreeSet<EventId> = accepted.iter().copied().collect();
    for &id in rejected {
        if accepted_set.contains(&id) {
            return Err(OracleError::AcceptedRejectedOverlap(id));
        }
    }
    Ok(())
}

/// Verify that two [`StateFingerprint`] values match across every confluence field.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] naming the first differing field.
pub fn check_fingerprint_match(
    expected: &StateFingerprint,
    actual: &StateFingerprint,
) -> Result<(), OracleError> {
    if expected.session_id != actual.session_id {
        return Err(OracleError::StateMismatch { field: "session_id" });
    }
    if expected.admission_count != actual.admission_count {
        return Err(OracleError::StateMismatch { field: "admission_count" });
    }
    if expected.is_root_exited != actual.is_root_exited {
        return Err(OracleError::StateMismatch { field: "is_root_exited" });
    }
    if expected.root_exit_tokens != actual.root_exit_tokens {
        return Err(OracleError::StateMismatch { field: "root_exit_tokens" });
    }
    if expected.scope_rollup != actual.scope_rollup {
        return Err(OracleError::StateMismatch { field: "scope_rollup" });
    }
    if expected.created_jobs != actual.created_jobs {
        return Err(OracleError::StateMismatch { field: "created_jobs" });
    }
    if expected.ready_atomic_transitions != actual.ready_atomic_transitions {
        return Err(OracleError::StateMismatch { field: "ready_atomic_transitions" });
    }
    if expected.ready_composite_entries != actual.ready_composite_entries {
        return Err(OracleError::StateMismatch { field: "ready_composite_entries" });
    }
    if expected.ready_composite_exits != actual.ready_composite_exits {
        return Err(OracleError::StateMismatch { field: "ready_composite_exits" });
    }
    if expected.pending_expansions != actual.pending_expansions {
        return Err(OracleError::StateMismatch { field: "pending_expansions" });
    }
    if expected.unmatched_guarded_tokens != actual.unmatched_guarded_tokens {
        return Err(OracleError::StateMismatch { field: "unmatched_guarded_tokens" });
    }
    if expected.scope_markings != actual.scope_markings {
        return Err(OracleError::StateMismatch { field: "scope_markings" });
    }
    if expected.scope_workflows != actual.scope_workflows {
        return Err(OracleError::StateMismatch { field: "scope_workflows" });
    }
    if expected.scope_continuations != actual.scope_continuations {
        return Err(OracleError::StateMismatch { field: "scope_continuations" });
    }
    if expected.scope_continuation_markings != actual.scope_continuation_markings {
        return Err(OracleError::StateMismatch { field: "scope_continuation_markings" });
    }
    if expected.jobs != actual.jobs {
        return Err(OracleError::StateMismatch { field: "jobs" });
    }
    if expected.late_notifications != actual.late_notifications {
        return Err(OracleError::StateMismatch { field: "late_notifications" });
    }
    if expected.retry_evidence_events != actual.retry_evidence_events {
        return Err(OracleError::StateMismatch { field: "retry_evidence_events" });
    }
    Ok(())
}

/// Check that no `Fact::JobRetried` supersedes a `Job` with an active
/// `Fact::CancelRequested`.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] with field `cancel_lineage_retry`.
pub fn check_cancel_lineage(view: ExecutionView<'_>) -> Result<(), OracleError> {
    let mut cancel_requested = BTreeSet::new();
    for ev in view.event_log().accepted() {
        match ev.payload() {
            Fact::CancelRequested { job, .. } => {
                let _ = cancel_requested.insert(*job);
            }
            Fact::JobRetried { superseded, .. } if cancel_requested.contains(superseded) => {
                return Err(OracleError::StateMismatch { field: "cancel_lineage_retry" });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Check admission capacity, accepted/rejected `EventId` disjointness, and full
/// `ExecutionState::replay` parity against the live `view`.
///
/// # Errors
///
/// Returns [`OracleError`] when admission count exceeds `capacity`, accepted and
/// rejected `EventId` sets overlap, replay fails, or replay diverges from `view`.
pub fn check_step_invariants(
    view: &ExecutionView<'_>,
    capacity: Capacity,
) -> Result<(), OracleError> {
    check_cancel_lineage(*view)?;
    let admitted = view.admission_count();
    if admitted > capacity.as_usize() {
        return Err(OracleError::CapacityExceeded { admitted, capacity });
    }

    let accepted_ids: Vec<EventId> = view.event_log().accepted().iter().map(Accepted::id).collect();
    let rejected_ids: Vec<EventId> = view.event_log().rejected().iter().copied().collect();
    let live_fp = StateFingerprint::from_view(view);

    check_disjoint_event_ids(&accepted_ids, &rejected_ids)
        .and_then(|()| {
            ExecutionState::replay(view.event_log().accepted()).map_err(OracleError::ReplayFailed)
        })
        .and_then(|replayed| {
            let replayed_fp = StateFingerprint::from_view(&replayed.view());
            check_fingerprint_match(&live_fp, &replayed_fp)
        })
}

/// Check admission capacity, accepted/rejected `EventId` disjointness, bijective
/// [`ContextStore::from_entries`] integrity, and full context-verified
/// `ExecutionState::replay_with_contexts` parity against `view`.
///
/// # Errors
///
/// Returns [`OracleError`] when admission count exceeds `capacity`, accepted and
/// rejected `EventId` sets overlap, `contexts` fails bijective reconstruction,
/// context-verified replay fails, or replay diverges from `view`.
pub fn check_step_invariants_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
    view: &ExecutionView<'_>,
    contexts: &ContextStore<Item>,
    capacity: Capacity,
) -> Result<(), OracleError> {
    check_cancel_lineage(*view)?;
    let admitted = view.admission_count();
    if admitted > capacity.as_usize() {
        return Err(OracleError::CapacityExceeded { admitted, capacity });
    }
    if ContextStore::from_entries(contexts.entries()).is_err() {
        return Err(OracleError::StateMismatch { field: "context_store_bijection" });
    }

    let accepted_ids: Vec<EventId> = view.event_log().accepted().iter().map(Accepted::id).collect();
    let rejected_ids: Vec<EventId> = view.event_log().rejected().iter().copied().collect();
    let live_fp = StateFingerprint::from_view(view);

    check_disjoint_event_ids(&accepted_ids, &rejected_ids)
        .and_then(|()| {
            ExecutionState::replay_with_contexts(view.event_log().accepted(), contexts)
                .map_err(OracleError::ReplayFailed)
        })
        .and_then(|replayed| {
            let replayed_fp = StateFingerprint::from_view(&replayed.view());
            check_fingerprint_match(&live_fp, &replayed_fp)
        })
}

/// Verify that `store.load_snapshot()` succeeds and matches the live `view`
/// across both accepted `Fact` sequence and permanently rejected `EventId` set.
///
/// # Errors
///
/// Returns [`OracleError::StoreLoadFailed`] when `store.load_snapshot()` fails,
/// or [`OracleError::StoreSnapshotMismatch`] when the loaded snapshot diverges
/// from `view.event_log()`.
pub fn check_store_parity(
    view: &ExecutionView<'_>,
    store: &impl EventLogStore,
) -> Result<(), OracleError> {
    let snapshot = store.load_snapshot().map_err(OracleError::StoreLoadFailed)?;
    if snapshot.accepted.as_slice() != view.event_log().accepted() {
        return Err(OracleError::StoreSnapshotMismatch { detail: "accepted" });
    }
    let rejected_set: BTreeSet<EventId> = snapshot.rejected.iter().copied().collect();
    if rejected_set.len() != snapshot.rejected.len() {
        return Err(OracleError::StoreSnapshotMismatch { detail: "rejected_duplicates" });
    }
    if &rejected_set != view.event_log().rejected() {
        return Err(OracleError::StoreSnapshotMismatch { detail: "rejected" });
    }
    Ok(())
}

/// Verify that `submitted_batch` obeys [`symbiote_scheduler::verify_ranked_prefix`]
/// against `pre_view` and `policy`.
///
/// # Errors
///
/// Returns [`OracleError::RankedPrefixViolation`] if `submitted_batch` exceeds
/// remaining admission capacity or is not an exact prefix of the ranked `Created` queue.
pub fn check_ranked_prefix<R: Ranker>(
    pre_view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
    submitted_batch: &[JobId],
) -> Result<(), OracleError> {
    if verify_ranked_prefix(pre_view, policy, submitted_batch) {
        Ok(())
    } else {
        Err(OracleError::RankedPrefixViolation { submitted: submitted_batch.to_vec() })
    }
}

/// Verify that if the latest accepted event in `view` is [`Fact::JobSubmitted`],
/// the submitted `JobId` formed a valid 1-element ranked prefix of the `Created`
/// queue immediately prior to that submission.
///
/// # Errors
///
/// Returns [`OracleError::ReplayFailed`] if replaying the prefix before the last
/// accepted event fails, or [`OracleError::RankedPrefixViolation`] if the submitted
/// `JobId` violated [`symbiote_scheduler::verify_ranked_prefix`].
pub fn check_last_submission_ranked_prefix<R: Ranker>(
    view: &ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
) -> Result<(), OracleError> {
    let accepted = view.event_log().accepted();
    let Some((last, prefix)) = accepted.split_last() else {
        return Ok(());
    };
    let Fact::JobSubmitted { job, .. } = last.payload() else {
        return Ok(());
    };
    let pre_state = ExecutionState::replay(prefix).map_err(OracleError::ReplayFailed)?;
    check_ranked_prefix(&pre_state.view(), policy, &[*job])
}

/// Generate `trials` randomized valid causal linearizations of `snapshot.accepted`
/// using Kahn's topological sort with [`SimRng`] tie-breaking and verify that every
/// linearization replays to the exact same [`StateFingerprint`].
///
/// # Errors
///
/// Returns [`OracleError`] when `snapshot` lists an overlapping accepted/rejected
/// `EventId`, fails baseline or trial replay, or violates replay confluence.
pub fn verify_replay_confluence(
    snapshot: &EventLogSnapshot,
    seed: u64,
    trials: usize,
) -> Result<ConfluenceReport, OracleError> {
    let accepted_ids: Vec<EventId> = snapshot.accepted.iter().map(Accepted::id).collect();
    check_disjoint_event_ids(&accepted_ids, &snapshot.rejected)?;

    let baseline = ExecutionState::replay(&snapshot.accepted).map_err(OracleError::ReplayFailed)?;
    let baseline_fp = StateFingerprint::from_view(&baseline.view());
    let (adj, base_in_degree) = build_precedence_table(&snapshot.accepted);

    let mut rng = SimRng::from_u64(seed);
    let mut distinct: BTreeSet<Vec<EventId>> = BTreeSet::new();

    (0..trials)
        .try_for_each(|_| {
            let order = kahn_linearize(&adj, &base_in_degree, &mut rng);
            let reordered: Vec<Accepted<Fact>> =
                order.iter().map(|&idx| snapshot.accepted[idx].clone()).collect();
            let order_ids: Vec<EventId> = reordered.iter().map(Accepted::id).collect();
            let _ = distinct.insert(order_ids);

            ExecutionState::replay(&reordered).map_err(OracleError::ReplayFailed).and_then(
                |replayed| {
                    let trial_fp = StateFingerprint::from_view(&replayed.view());
                    check_fingerprint_match(&baseline_fp, &trial_fp)
                },
            )
        })
        .map(|()| ConfluenceReport {
            seed: SimSeed(seed),
            trials_passed: trials,
            accepted_events: snapshot.accepted.len(),
            distinct_linearizations: distinct.len(),
            fingerprint: baseline_fp,
        })
}

/// Generate `trials` randomized valid causal linearizations of `snapshot.accepted`
/// using Kahn's topological sort with [`SimRng`] tie-breaking and verify that every
/// linearization passes [`ExecutionState::replay_with_contexts`] against `contexts`
/// and converges to an identical [`StateFingerprint`].
///
/// # Errors
///
/// Returns [`OracleError`] when `snapshot` lists an overlapping accepted/rejected
/// `EventId`, fails context-verified baseline or trial replay, or violates replay confluence.
pub fn verify_replay_confluence_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
    snapshot: &EventLogSnapshot,
    contexts: &ContextStore<Item>,
    seed: u64,
    trials: usize,
) -> Result<ConfluenceReport, OracleError> {
    let accepted_ids: Vec<EventId> = snapshot.accepted.iter().map(Accepted::id).collect();
    check_disjoint_event_ids(&accepted_ids, &snapshot.rejected)?;

    let baseline = ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
        .map_err(OracleError::ReplayFailed)?;
    let baseline_fp = StateFingerprint::from_view(&baseline.view());
    let (adj, base_in_degree) = build_precedence_table(&snapshot.accepted);

    let mut rng = SimRng::from_u64(seed);
    let mut distinct: BTreeSet<Vec<EventId>> = BTreeSet::new();

    (0..trials)
        .try_for_each(|_| {
            let order = kahn_linearize(&adj, &base_in_degree, &mut rng);
            let reordered: Vec<Accepted<Fact>> =
                order.iter().map(|&idx| snapshot.accepted[idx].clone()).collect();
            let order_ids: Vec<EventId> = reordered.iter().map(Accepted::id).collect();
            let _ = distinct.insert(order_ids);

            ExecutionState::replay_with_contexts(&reordered, contexts)
                .map_err(OracleError::ReplayFailed)
                .and_then(|replayed| {
                    let trial_fp = StateFingerprint::from_view(&replayed.view());
                    check_fingerprint_match(&baseline_fp, &trial_fp)
                })
        })
        .map(|()| ConfluenceReport {
            seed: SimSeed(seed),
            trials_passed: trials,
            accepted_events: snapshot.accepted.len(),
            distinct_linearizations: distinct.len(),
            fingerprint: baseline_fp,
        })
}

fn add_edge(adj: &mut [BTreeSet<usize>], in_degree: &mut [usize], from: usize, to: usize) {
    in_degree[to] += usize::from(adj[from].insert(to));
}

fn build_precedence_table(events: &[Accepted<Fact>]) -> (Vec<BTreeSet<usize>>, Vec<usize>) {
    let count = events.len();
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count];
    let mut in_degree: Vec<usize> = vec![0; count];
    let mut id_to_index: BTreeMap<EventId, usize> = BTreeMap::new();

    for (idx, event) in events.iter().enumerate() {
        let _ = id_to_index.insert(event.id(), idx);
    }

    // Direct causal ancestor edges declared on every Fact (pure Fact::causes()).
    for (idx, event) in events.iter().enumerate() {
        for cause_id in event.payload().causes() {
            let _ = id_to_index.get(cause_id).map(|&cause_idx| {
                add_edge(&mut adj, &mut in_degree, cause_idx, idx);
            });
        }
    }

    (adj, in_degree)
}

fn kahn_linearize(
    adj: &[BTreeSet<usize>],
    base_in_degree: &[usize],
    rng: &mut SimRng,
) -> Vec<usize> {
    let count = adj.len();
    let mut in_degree = base_in_degree.to_vec();
    let mut ready: Vec<usize> = (0..count).filter(|&i| in_degree[i] == 0).collect();
    let mut order = Vec::with_capacity(count);

    while !ready.is_empty() {
        let pick = rng.next_usize_below(ready.len());
        let node = ready.swap_remove(pick);
        order.push(node);
        for &next in &adj[node] {
            in_degree[next] -= 1;
            if in_degree[next] == 0 {
                ready.push(next);
            }
        }
    }

    order
}

#[cfg(test)]
mod tests {
    use core::hash::Hash;

    use symbiote_atlas::{composite_step, fan_out_join, sequence};
    use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, FailureKind, INITIAL_REVISION_ID, JobId,
        KernelError, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, RevisionId,
        ScopeDrainState, ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
    use symbiote_scheduler::Capacity;

    use super::{
        InvariantOracle, OracleError, StateFingerprint, check_disjoint_event_ids,
        check_fingerprint_match, check_step_invariants, check_store_parity,
        verify_replay_confluence,
    };

    fn apply_seq_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        cmds: Vec<(u16, u64, Command)>,
        contexts: &ContextStore<Item>,
    ) -> Option<ExecutionState> {
        cmds.into_iter().try_fold(ExecutionState::new(), |mut st, (p, s, cmd)| {
            EventId::try_new(p, s)
                .ok()
                .and_then(|eid| st.apply_with_contexts(Proposal::new(eid, cmd), contexts).ok())
                .map(|_| st)
        })
    }

    fn apply_seq(cmds: Vec<(u16, u64, Command)>) -> Option<ExecutionState> {
        cmds.into_iter().try_fold(ExecutionState::new(), |mut st, (p, s, cmd)| {
            EventId::try_new(p, s)
                .ok()
                .and_then(|eid| st.apply(Proposal::new(eid, cmd)).ok())
                .map(|_| st)
        })
    }

    fn create_cmd(
        scope: ScopeInstanceId,
        job: JobId,
        transition: TransitionId,
        selected_indices: Vec<usize>,
    ) -> Command {
        Command::CreateJob { scope, job, transition, selected_indices }
    }

    fn succeed_cmd(
        job: JobId,
        ctx: ContextId,
        tag: GuardTag,
        proposed_expansion: Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>>,
    ) -> Command {
        Command::ReportSuccess { job, outcome: tag, output_context_id: ctx, proposed_expansion }
    }

    fn build_fork_join_state() -> Option<ExecutionState> {
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();
        wf.and_then(|wf| {
            apply_seq(vec![
                (
                    1,
                    1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                ),
                (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                (2, 1, Command::MarkRunning { job: j1 }),
                (2, 2, succeed_cmd(j1, ctx, tag, None)),
                (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                (1, 8, Command::RequestCancel { job: j3 }),
                (2, 3, Command::MarkRunning { job: j2 }),
                (2, 4, Command::MarkRunning { job: j3 }),
                (1, 9, Command::RequestCancel { job: j2 }),
                (2, 5, succeed_cmd(j2, ctx, tag, None)),
                (2, 6, succeed_cmd(j3, ctx, tag, None)),
                (1, 10, create_cmd(ROOT_SCOPE_ID, j4, TransitionId::const_new::<4>(), vec![0, 0])),
                (1, 11, Command::SubmitJob { job: j4, deadline_epoch_ms: None }),
                (2, 7, Command::MarkRunning { job: j4 }),
                (2, 8, succeed_cmd(j4, ctx, tag, None)),
            ])
        })
    }

    fn evid_cmd(job: JobId, evidence: RetrySafetyEvidence) -> Command {
        Command::RecordRetryEvidence { job, evidence }
    }

    fn splice_cmd(
        scope: ScopeInstanceId,
        source_result_event: EventId,
        new_revision: RevisionId,
    ) -> Command {
        Command::AdmitSplice { scope, source_result_event, new_revision }
    }

    fn reject_splice_cmd(scope: ScopeInstanceId, source_result_event: EventId) -> Command {
        Command::RejectSplice { scope, source_result_event }
    }

    fn build_retry_splice_state() -> Option<ExecutionState> {
        let wf = sequence(vec![CapabilityId::const_new::<2>()])
            .ok()
            .and_then(|c| composite_step(c).ok())?;
        let e1 = sequence(vec![CapabilityId::const_new::<3>()]).ok()?;
        let e2 = sequence(vec![CapabilityId::const_new::<4>()]).ok()?;
        let mut ctx_store = ContextStore::<String>::new();
        let ctx = ctx_store.intern(Context::empty()).ok()?;
        let tag = GuardTag::const_new::<1>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();
        let evid_id = EventId::try_new(2, 2).ok()?;
        let succ_j2 = EventId::try_new(2, 4).ok()?;
        let succ_j3 = EventId::try_new(2, 8).ok()?;

        apply_seq(vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ),
            (
                1,
                2,
                Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope: c_scope,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                    entry_context_id: ctx,
                },
            ),
            (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
            (1, 4, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
            (2, 1, Command::MarkInDoubt { job: j1 }),
            (
                2,
                2,
                evid_cmd(
                    j1,
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                ),
            ),
            (1, 5, Command::RetryJob { superseded: j1, replacement: j2, evidence_event: evid_id }),
            (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
            (2, 3, Command::MarkRunning { job: j2 }),
            (2, 4, succeed_cmd(j2, ctx, tag, Some(e1))),
            (1, 7, splice_cmd(c_scope, succ_j2, RevisionId::const_new::<2>())),
            (1, 8, create_cmd(c_scope, j3, TransitionId::const_new::<2>(), vec![0])),
            (1, 9, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
            (2, 5, Command::MarkInDoubt { job: j3 }),
            (
                2,
                6,
                evid_cmd(
                    j3,
                    RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<9>()),
                ),
            ),
            (2, 7, Command::ReconcileRunning { job: j3 }),
            (2, 8, succeed_cmd(j3, ctx, tag, Some(e2))),
            (1, 10, splice_cmd(c_scope, succ_j3, RevisionId::const_new::<3>())),
            (1, 11, create_cmd(c_scope, j4, TransitionId::const_new::<3>(), vec![0])),
            (1, 12, Command::SubmitJob { job: j4, deadline_epoch_ms: None }),
            (2, 9, Command::MarkInDoubt { job: j4 }),
            (
                2,
                10,
                evid_cmd(
                    j4,
                    RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<10>()),
                ),
            ),
            (2, 11, Command::ReportFailure { job: j4, reason: FailureKind::TimedOut }),
        ])
    }

    mod oracle_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let checked = EventId::try_new(1, 2).ok().map(|eid| {
                let cases = [
                    OracleError::CapacityExceeded {
                        admitted: 3,
                        capacity: Capacity::const_new::<2>(),
                    },
                    OracleError::AcceptedRejectedOverlap(eid),
                    OracleError::ReplayFailed(KernelError::SessionNotStarted),
                    OracleError::StateMismatch { field: "admission_count" },
                    OracleError::StoreLoadFailed(StoreError::Backend("io failed".to_owned())),
                    OracleError::StoreSnapshotMismatch { detail: "accepted" },
                    OracleError::RankedPrefixViolation { submitted: vec![JobId::const_new::<2>()] },
                ];
                for err in cases {
                    assert_eq!(err.clone(), err);
                    assert_ne!(format!("{err:?}"), "");
                    assert_ne!(err.to_string(), "");
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod check_ranked_prefix {
        use symbiote_atlas::fan_out_join;
        use symbiote_scheduler::{CapabilityPriorityRanker, CausalFifoRanker, SchedulerPolicy};

        use super::*;
        use crate::oracle::{check_last_submission_ranked_prefix, check_ranked_prefix};

        fn two_created_jobs_state() -> Option<ExecutionState> {
            let wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<20>(), CapabilityId::const_new::<10>()],
                CapabilityId::const_new::<30>(),
            )
            .ok()?;
            let mut state = ExecutionState::new();
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            let split = state.view().ready_atomic_transitions().first().cloned()?;
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 2).ok()?,
                        Command::CreateJob {
                            job: JobId::const_new::<1>(),
                            scope: split.scope,
                            transition: split.transition,
                            selected_indices: split.selected_indices,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 3).ok()?,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 4).ok()?,
                        Command::MarkRunning { job: JobId::const_new::<1>() },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 5).ok()?,
                        Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            output_context_id: ContextId::const_new::<2>(),
                            proposed_expansion: None,
                        },
                    ))
                    .ok()?,
            );
            let ready = state.view().ready_atomic_transitions();
            let first = ready.first()?.clone();
            let second = ready.get(1)?.clone();
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 6).ok()?,
                        Command::CreateJob {
                            job: JobId::const_new::<2>(),
                            scope: first.scope,
                            transition: first.transition,
                            selected_indices: first.selected_indices,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 7).ok()?,
                        Command::CreateJob {
                            job: JobId::const_new::<3>(),
                            scope: second.scope,
                            transition: second.transition,
                            selected_indices: second.selected_indices,
                        },
                    ))
                    .ok()?,
            );
            Some(state)
        }

        #[test]
        fn validates_fifo_and_capability_priority_prefixes_and_rejects_out_of_order_submissions() {
            let checked = two_created_jobs_state().map(|mut state| {
                let fifo = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                let cap_prio =
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                let cap_one = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);

                assert_eq!(
                    InvariantOracle::check_ranked_prefix(
                        &state.view(),
                        &fifo,
                        &[JobId::const_new::<2>()],
                    ),
                    Ok(())
                );
                assert_eq!(
                    check_ranked_prefix(
                        &state.view(),
                        &fifo,
                        &[JobId::const_new::<2>(), JobId::const_new::<3>()],
                    ),
                    Ok(())
                );
                assert_eq!(
                    check_ranked_prefix(
                        &state.view(),
                        &cap_one,
                        &[JobId::const_new::<2>(), JobId::const_new::<3>()],
                    ),
                    Err(OracleError::RankedPrefixViolation {
                        submitted: vec![JobId::const_new::<2>(), JobId::const_new::<3>()],
                    })
                );
                // CapabilityPriority ranks Job 3 (Capability 10) ahead of Job 2 (Capability 20).
                assert_eq!(
                    check_ranked_prefix(&state.view(), &cap_prio, &[JobId::const_new::<3>()]),
                    Ok(())
                );
                assert!(
                    check_ranked_prefix(&state.view(), &cap_prio, &[JobId::const_new::<2>()])
                        .is_err()
                );

                // Before any submission, check_last_submission_ranked_prefix is a no-op.
                assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(&state.view(), &fifo),
                    Ok(())
                );
                if let Ok(eid) = EventId::try_new(1, 8) {
                    assert!(
                        state
                            .apply(Proposal::new(
                                eid,
                                Command::SubmitJob {
                                    job: JobId::const_new::<2>(),
                                    deadline_epoch_ms: None
                                },
                            ))
                            .is_ok()
                    );
                    assert_eq!(check_last_submission_ranked_prefix(&state.view(), &fifo), Ok(()));
                    assert!(check_last_submission_ranked_prefix(&state.view(), &cap_prio).is_err());
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod check_store_parity {
        use symbiote_event_log::Accepted;
        use symbiote_kernel::Fact;

        use super::*;

        struct StaticSnapshotStore(Result<EventLogSnapshot, StoreError>);

        impl EventLogStore for StaticSnapshotStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                self.0.clone()
            }

            fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
                Ok(())
            }

            fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
                Ok(())
            }
        }

        #[test]
        fn passes_on_exact_match_and_detects_load_error_and_all_divergences() {
            let checked = build_fork_join_state()
                .zip(EventId::try_new(2, 99).ok())
                .zip(EventId::try_new(2, 100).ok())
                .map(|((mut state, rej_a), rej_b)| {
                    // Add two rejected EventIds to live state.
                    assert!(state.restore_rejected(rej_a).is_ok());
                    assert!(state.restore_rejected(rej_b).is_ok());

                    // Build matching InMemoryEventLogStore (with rejected IDs in reverse order).
                    let mut store = InMemoryEventLogStore::new();
                    for accepted in state.view().event_log().accepted() {
                        assert_eq!(store.persist_accepted(accepted), Ok(()));
                    }
                    assert_eq!(store.persist_rejected(rej_b, "late"), Ok(()));
                    assert_eq!(store.persist_rejected(rej_a, "stale"), Ok(()));

                    assert_eq!(check_store_parity(&state.view(), &store), Ok(()));
                    assert_eq!(InvariantOracle::check_store_parity(&state.view(), &store), Ok(()));

                    // Load failure surfaces as StoreLoadFailed.
                    let load_err = StoreError::Backend("disk offline".to_owned());
                    let failing = StaticSnapshotStore(Err(load_err.clone()));
                    assert_eq!(
                        check_store_parity(&state.view(), &failing),
                        Err(OracleError::StoreLoadFailed(load_err))
                    );

                    // Accepted divergence surfaces as StoreSnapshotMismatch { detail: "accepted" }.
                    let base_snap = store.load_snapshot();
                    assert!(base_snap.is_ok());
                    if let Ok(base_snap) = base_snap {
                        let mut missing_accepted = base_snap.clone();
                        drop(missing_accepted.accepted.pop());
                        assert_eq!(
                            check_store_parity(
                                &state.view(),
                                &StaticSnapshotStore(Ok(missing_accepted))
                            ),
                            Err(OracleError::StoreSnapshotMismatch { detail: "accepted" })
                        );

                        // Duplicate rejected ID surfaces as StoreSnapshotMismatch { detail: "rejected_duplicates" }.
                        let mut dup_rejected = base_snap.clone();
                        dup_rejected.rejected.push(rej_a);
                        assert_eq!(
                            check_store_parity(
                                &state.view(),
                                &StaticSnapshotStore(Ok(dup_rejected))
                            ),
                            Err(OracleError::StoreSnapshotMismatch {
                                detail: "rejected_duplicates"
                            })
                        );

                        // Missing rejected ID surfaces as StoreSnapshotMismatch { detail: "rejected" }.
                        let mut missing_rejected = base_snap;
                        let _ = missing_rejected.rejected.pop();
                        assert_eq!(
                            check_store_parity(
                                &state.view(),
                                &StaticSnapshotStore(Ok(missing_rejected))
                            ),
                            Err(OracleError::StoreSnapshotMismatch { detail: "rejected" })
                        );
                    }
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod check_disjoint_event_ids {
        use super::*;

        #[test]
        fn accepts_disjoint_sets_and_rejects_overlap() {
            let checked =
                EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok()).map(|(a, b)| {
                    assert_eq!(check_disjoint_event_ids(&[a], &[b]), Ok(()));
                    assert_eq!(
                        check_disjoint_event_ids(&[a, b], &[b]),
                        Err(OracleError::AcceptedRejectedOverlap(b))
                    );
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod check_fingerprint_match {
        use std::collections::BTreeMap;

        use symbiote_event_log::CausalDepth;
        use symbiote_kernel::{
            CreatedJobSummary, JobPhase, JobRecord, KernelToken, ReadyTransition,
            SpliceAdmissibility, UnmatchedDataToken,
        };
        use symbiote_petri::{Marking, PlaceId};

        use super::*;

        fn sample_base_fingerprint() -> StateFingerprint {
            StateFingerprint {
                session_id: Some(SessionId::const_new::<1>()),
                admission_count: 1,
                is_root_exited: false,
                root_exit_tokens: Vec::new(),
                scope_rollup: vec![ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    revision: INITIAL_REVISION_ID,
                    open_jobs: 1,
                    completed_jobs: 0,
                    output_state: ScopeOutputState::Pending,
                    drain_state: ScopeDrainState::Active,
                }],
                created_jobs: Vec::new(),
                ready_atomic_transitions: Vec::new(),
                ready_composite_entries: Vec::new(),
                ready_composite_exits: Vec::new(),
                pending_expansions: Vec::new(),
                unmatched_guarded_tokens: Vec::new(),
                scope_markings: BTreeMap::new(),
                scope_workflows: BTreeMap::new(),
                scope_continuations: BTreeMap::new(),
                scope_continuation_markings: BTreeMap::new(),
                jobs: BTreeMap::new(),
                late_notifications: BTreeMap::new(),
                retry_evidence_events: BTreeMap::new(),
            }
        }

        fn assert_field_mismatch(
            base: &StateFingerprint,
            field: &'static str,
            mutate: impl FnOnce(&mut StateFingerprint),
        ) {
            let mut altered = base.clone();
            mutate(&mut altered);
            assert_eq!(
                check_fingerprint_match(base, &altered),
                Err(OracleError::StateMismatch { field })
            );
        }

        #[test]
        fn detects_mismatch_on_every_observable_field() {
            let checked = EventId::try_new(1, 1)
                .ok()
                .zip(sequence(vec![CapabilityId::const_new::<1>()]).ok())
                .map(|(eid, wf)| {
                    let base = sample_base_fingerprint();
                    assert_eq!(check_fingerprint_match(&base, &base), Ok(()));

                    let tok = KernelToken::new(
                        eid,
                        ContextId::const_new::<1>(),
                        GuardTag::const_new::<1>(),
                    );
                    let ready = ReadyTransition {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    };
                    let job_rec = JobRecord {
                        job_id: JobId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability: CapabilityId::const_new::<1>(),
                        phase: JobPhase::Created,
                        cancel_requested: false,
                        input_tokens: Vec::new(),
                        causal_depth: CausalDepth::ZERO,
                        deadline_epoch_ms: None,
                    };

                    assert_field_mismatch(&base, "session_id", |fp| fp.session_id = None);
                    assert_field_mismatch(&base, "admission_count", |fp| fp.admission_count = 2);
                    assert_field_mismatch(&base, "is_root_exited", |fp| fp.is_root_exited = true);
                    assert_field_mismatch(&base, "root_exit_tokens", |fp| {
                        fp.root_exit_tokens.push(tok);
                    });
                    assert_field_mismatch(&base, "scope_rollup", |fp| fp.scope_rollup.clear());
                    assert_field_mismatch(&base, "created_jobs", |fp| {
                        fp.created_jobs.push(CreatedJobSummary {
                            job_id: JobId::const_new::<1>(),
                            scope: ROOT_SCOPE_ID,
                            revision: INITIAL_REVISION_ID,
                            transition: TransitionId::const_new::<1>(),
                            capability: CapabilityId::const_new::<1>(),
                            causal_depth: CausalDepth::ZERO,
                        });
                    });
                    assert_field_mismatch(&base, "ready_atomic_transitions", |fp| {
                        fp.ready_atomic_transitions.push(ready.clone());
                    });
                    assert_field_mismatch(&base, "ready_composite_entries", |fp| {
                        fp.ready_composite_entries.push(ready);
                    });
                    assert_field_mismatch(&base, "ready_composite_exits", |fp| {
                        fp.ready_composite_exits.push((ScopeInstanceId::const_new::<2>(), 0));
                    });
                    assert_field_mismatch(&base, "pending_expansions", |fp| {
                        fp.pending_expansions.push((
                            ROOT_SCOPE_ID,
                            eid,
                            Some(SpliceAdmissibility::Admissible),
                        ));
                    });
                    assert_field_mismatch(&base, "unmatched_guarded_tokens", |fp| {
                        fp.unmatched_guarded_tokens.push(UnmatchedDataToken {
                            scope: ROOT_SCOPE_ID,
                            place: PlaceId::const_new::<1>(),
                            token_index: 0,
                            token: tok,
                        });
                    });
                    assert_field_mismatch(&base, "scope_markings", |fp| {
                        drop(fp.scope_markings.insert(
                            ROOT_SCOPE_ID,
                            Marking::with_token(PlaceId::const_new::<1>(), tok),
                        ));
                    });
                    assert_field_mismatch(&base, "scope_workflows", |fp| {
                        drop(fp.scope_workflows.insert(ROOT_SCOPE_ID, wf));
                    });
                    assert_field_mismatch(&base, "jobs", |fp| {
                        drop(fp.jobs.insert(JobId::const_new::<1>(), job_rec));
                    });
                    assert_field_mismatch(&base, "late_notifications", |fp| {
                        drop(fp.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                    });
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn detects_mismatch_on_continuation_fields() {
            let checked = EventId::try_new(1, 1)
                .ok()
                .zip(sequence(vec![CapabilityId::const_new::<1>()]).ok())
                .map(|(eid, wf)| {
                    let base = sample_base_fingerprint();
                    let tok = KernelToken::new(
                        eid,
                        ContextId::const_new::<1>(),
                        GuardTag::const_new::<1>(),
                    );
                    assert_field_mismatch(&base, "scope_continuations", |fp| {
                        drop(
                            fp.scope_continuations
                                .insert(ROOT_SCOPE_ID, vec![(RevisionId::const_new::<3>(), wf)]),
                        );
                    });
                    assert_field_mismatch(&base, "scope_continuation_markings", |fp| {
                        drop(fp.scope_continuation_markings.insert(
                            ROOT_SCOPE_ID,
                            vec![(
                                RevisionId::const_new::<3>(),
                                Marking::with_token(PlaceId::const_new::<1>(), tok),
                            )],
                        ));
                    });
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod check_step_invariants {
        use super::*;

        #[test]
        fn passes_within_capacity_and_rejects_excess_admissions() {
            let wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let state = wf.and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (
                        2,
                        2,
                        Command::ReportSuccess {
                            job: j1,
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        },
                    ),
                    (
                        1,
                        4,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j2,
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        1,
                        5,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j3,
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                    (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                ])
            });
            let checked = state.map(|st| {
                assert_eq!(
                    InvariantOracle::check_step_invariants(&st.view(), Capacity::const_new::<2>()),
                    Ok(())
                );
                assert_eq!(
                    check_step_invariants(&st.view(), Capacity::const_new::<1>()),
                    Err(OracleError::CapacityExceeded {
                        admitted: 2,
                        capacity: Capacity::const_new::<1>(),
                    })
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn with_contexts_passes_valid_store_and_rejects_missing_context() {
            let checked = build_fork_join_state().map(|st| {
                let mut valid_contexts = ContextStore::<String>::new();
                let _ = valid_contexts.intern(symbiote_context::Context::empty());
                let cap = Capacity::const_new::<4>();
                assert_eq!(
                    InvariantOracle::check_step_invariants_with_contexts(
                        &st.view(),
                        &valid_contexts,
                        cap,
                    ),
                    Ok(())
                );
                let snap = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                let confluence = InvariantOracle::verify_replay_confluence_with_contexts(
                    &snap,
                    &valid_contexts,
                    19,
                    8,
                );
                assert!(matches!(
                    confluence,
                    Ok(ref rep) if rep.trials_passed == 8 && rep.seed == crate::SimSeed(19)
                ));

                // Empty ContextStore lacks ContextId(1) -> ReplayFailed(MissingContext).
                let empty_contexts = ContextStore::<String>::new();
                assert!(matches!(
                    InvariantOracle::check_step_invariants_with_contexts(
                        &st.view(),
                        &empty_contexts,
                        cap,
                    ),
                    Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
                ));
                assert!(matches!(
                    InvariantOracle::verify_replay_confluence_with_contexts(
                        &snap,
                        &empty_contexts,
                        19,
                        4,
                    ),
                    Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
                ));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod invariant_oracle {
        use super::*;

        mod verify_replay_confluence_with_contexts {
            use symbiote_context::ContextStore;
            use symbiote_kernel::KernelError;

            use crate::{InvariantOracle, OracleError, SimSeed};

            use super::*;

            #[test]
            fn forwards_seed_and_trials_and_enforces_context_and_overlap_checks() {
                let checked = build_fork_join_state().map(|st| {
                    let mut valid_contexts = ContextStore::<String>::new();
                    let _ = valid_contexts.intern(symbiote_context::Context::empty());
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    let report = InvariantOracle::verify_replay_confluence_with_contexts(
                        &snapshot,
                        &valid_contexts,
                        42,
                        16,
                    );
                    let verified = report.map(|rep| {
                        assert_eq!(rep.seed, SimSeed(42));
                        assert_eq!(rep.trials_passed, 16);
                        assert_eq!(rep.accepted_events, snapshot.accepted.len());
                        assert!(rep.distinct_linearizations >= 2);
                        assert!(rep.fingerprint.is_root_exited);
                    });
                    assert_eq!(verified, Ok(()));

                    let empty_contexts = ContextStore::<String>::new();
                    assert!(matches!(
                        InvariantOracle::verify_replay_confluence_with_contexts(
                            &snapshot,
                            &empty_contexts,
                            42,
                            4,
                        ),
                        Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
                    ));

                    let overlap = EventLogSnapshot {
                        accepted: snapshot.accepted.clone(),
                        rejected: vec![snapshot.accepted[0].id()],
                    };
                    assert_eq!(
                        InvariantOracle::verify_replay_confluence_with_contexts(
                            &overlap,
                            &valid_contexts,
                            42,
                            4,
                        ),
                        Err(OracleError::AcceptedRejectedOverlap(snapshot.accepted[0].id()))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod verify_replay_confluence_with_contexts {
        use crate::{SimSeed, verify_replay_confluence_with_contexts};

        use super::*;

        #[test]
        fn proves_context_verified_confluence_and_rejects_missing_or_overlapping_snapshots() {
            let checked = build_fork_join_state().map(|st| {
                let mut valid_contexts = ContextStore::<String>::new();
                let _ = valid_contexts.intern(symbiote_context::Context::empty());
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                let report =
                    verify_replay_confluence_with_contexts(&snapshot, &valid_contexts, 73, 16);
                let verified = report.map(|rep| {
                    assert_eq!(rep.seed, SimSeed(73));
                    assert_eq!(rep.trials_passed, 16);
                    assert_eq!(rep.accepted_events, snapshot.accepted.len());
                    assert!(rep.distinct_linearizations >= 2);
                    assert!(rep.fingerprint.is_root_exited);
                });
                assert_eq!(verified, Ok(()));

                let empty_contexts = ContextStore::<String>::new();
                assert!(matches!(
                    verify_replay_confluence_with_contexts(&snapshot, &empty_contexts, 73, 4),
                    Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
                ));

                let overlap = EventLogSnapshot {
                    accepted: snapshot.accepted.clone(),
                    rejected: vec![snapshot.accepted[0].id()],
                };
                assert_eq!(
                    verify_replay_confluence_with_contexts(&overlap, &valid_contexts, 73, 4),
                    Err(OracleError::AcceptedRejectedOverlap(snapshot.accepted[0].id()))
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod verify_replay_confluence {
        use super::*;

        #[test]
        fn proves_confluence_across_random_linearizations_with_concurrent_branches() {
            let checked = build_fork_join_state().map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                let report = InvariantOracle::verify_replay_confluence(&snapshot, 42, 16);
                let verified = report.map(|rep| {
                    assert_eq!(rep.trials_passed, 16);
                    assert_eq!(rep.accepted_events, snapshot.accepted.len());
                    assert!(rep.distinct_linearizations >= 2);
                    assert!(rep.fingerprint.is_root_exited);
                    assert_eq!(rep.fingerprint.admission_count, 0);
                });
                assert_eq!(verified, Ok(()));

                // Reject overlapping accepted/rejected snapshot.
                let overlap = EventLogSnapshot {
                    accepted: snapshot.accepted.clone(),
                    rejected: vec![snapshot.accepted[0].id()],
                };
                assert_eq!(
                    verify_replay_confluence(&overlap, 42, 4),
                    Err(OracleError::AcceptedRejectedOverlap(snapshot.accepted[0].id()))
                );

                // Reject invalid baseline snapshot (missing SessionStarted).
                let broken = EventLogSnapshot {
                    accepted: snapshot.accepted[1..].to_vec(),
                    rejected: Vec::new(),
                };
                assert!(matches!(
                    verify_replay_confluence(&broken, 42, 4),
                    Err(OracleError::ReplayFailed(_))
                ));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn preserves_retry_evidence_reconcile_and_multi_splice_precedence() {
            let checked = build_retry_splice_state().map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                verify_replay_confluence(&snapshot, 77, 12)
            });
            assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 12));
        }

        fn build_fork_with_side_terminal(
            side_composite: Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>>,
        ) -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
            use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let t1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let t2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok()?;
            let t3 = match side_composite {
                Some(child) => Transition::try_composite(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    child,
                )
                .ok()?,
                None => Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?,
            };
            let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5], vec![t1, t2, t3]).ok()?;
            WorkflowNet::try_new(net, p1, p4, vec![p5]).ok()
        }

        /// Regression test for sibling bug 1a: `CompositeExited(child_scope)`
        /// is causally concurrent with same-scope `JobCreated(child_scope)` and
        /// replays confluently across all causal linearizations.
        #[test]
        fn child_scope_exit_replays_confluently_across_concurrent_job_created() {
            let parent_wf =
                build_fork_with_side_terminal(None).and_then(|c| composite_step(c).ok());
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let c_scope = ScopeInstanceId::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let checked = parent_wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: c_scope,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                                entry_context_id: ctx,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (2, 4, succeed_cmd(j2, ctx, tag, None)),
                        (1, 7, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                        (
                            1,
                            8,
                            Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 },
                        ),
                    ])
                })
                .map(|st| {
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    verify_replay_confluence(&snapshot, 1, 16)
                });
            assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
        }

        /// Regression test for sibling bug 1b: `CompositeExited(child_scope)`
        /// is causally concurrent with same-scope `CompositeEntered(child_scope)`
        /// and replays confluently across all causal linearizations.
        #[test]
        fn child_scope_exit_replays_confluently_across_concurrent_composite_entered() {
            let parent_wf = sequence(vec![CapabilityId::const_new::<9>()])
                .ok()
                .and_then(|gc| build_fork_with_side_terminal(Some(gc)))
                .and_then(|c| composite_step(c).ok());
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let c_scope = ScopeInstanceId::const_new::<2>();
            let gc_scope = ScopeInstanceId::const_new::<3>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let checked = parent_wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: c_scope,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                                entry_context_id: ctx,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (2, 4, succeed_cmd(j2, ctx, tag, None)),
                        (
                            1,
                            7,
                            Command::EnterComposite {
                                parent_scope: c_scope,
                                child_scope: gc_scope,
                                transition: TransitionId::const_new::<3>(),
                                selected_indices: vec![0],
                                entry_context_id: ctx,
                            },
                        ),
                        (
                            1,
                            8,
                            Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 },
                        ),
                    ])
                })
                .map(|st| {
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    verify_replay_confluence(&snapshot, 1, 16)
                });
            assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
        }

        /// Regression test for sibling bug 1c: `CompositeExited(child_scope)`
        /// is causally concurrent with same-scope `SpliceAdmitted(child_scope)` and
        /// replays confluently across all causal linearizations.
        #[test]
        fn child_scope_exit_replays_confluently_across_concurrent_splice_admitted() {
            let parent_wf =
                build_fork_with_side_terminal(None).and_then(|c| composite_step(c).ok());
            let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let c_scope = ScopeInstanceId::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let succ_j3 = EventId::try_new(2, 4).ok();
            let checked = parent_wf
                .zip(exp_wf)
                .zip(succ_j3)
                .and_then(|((wf, exp), succ_j3)| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: c_scope,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                                entry_context_id: ctx,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                        (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j3 }),
                        (2, 4, succeed_cmd(j3, ctx, tag, Some(exp))),
                        (1, 8, splice_cmd(c_scope, succ_j3, RevisionId::const_new::<2>())),
                        (1, 9, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (2, 5, Command::MarkRunning { job: j2 }),
                        (2, 6, succeed_cmd(j2, ctx, tag, None)),
                        (
                            1,
                            10,
                            Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 },
                        ),
                    ])
                })
                .map(|st| {
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    verify_replay_confluence(&snapshot, 1, 16)
                });
            assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
        }

        /// Regression test for sibling bug 2 (`JobCreated`): same-scope
        /// `SpliceAdmitted` cites every pre-splice `JobCreated` structural reader
        /// at the superseded revision, so pure `Fact::causes()` forbids stale
        /// post-splice ordering while preserving concurrency among same-revision
        /// readers.
        #[test]
        fn pre_splice_job_created_replays_confluently_under_pure_fact_causes() {
            use symbiote_event_log::CausalRecord;

            let wf = build_fork_with_side_terminal(None);
            let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let succ_j2 = EventId::try_new(2, 4).ok();
            let checked = wf
                .zip(exp_wf)
                .zip(succ_j2)
                .and_then(|((wf, exp), succ_j2)| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (
                            3,
                            1,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (1, 4, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (2, 4, succeed_cmd(j2, ctx, tag, Some(exp))),
                        (
                            4,
                            1,
                            create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0]),
                        ),
                        (1, 5, splice_cmd(ROOT_SCOPE_ID, succ_j2, RevisionId::const_new::<2>())),
                    ])
                })
                .map(|st| {
                    let accepted = st.view().event_log().accepted().to_vec();
                    let len = accepted.len();
                    let j2_created_id = accepted[5].id();
                    let j3_created_id = accepted[len - 2].id();
                    let splice_causes = accepted[len - 1].payload().causes();
                    assert!(splice_causes.contains(&j2_created_id));
                    assert!(splice_causes.contains(&j3_created_id));

                    // Swapping pre-splice JobCreated across same-scope SpliceAdmitted
                    // is causally forbidden under pure Fact::causes().
                    let mut invalid = accepted.clone();
                    invalid.swap(len - 2, len - 1);
                    let invalid_ids: Vec<EventId> =
                        invalid.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(!st.event_log().is_valid_causal_order(&invalid_ids));

                    // Moving concurrent pre-splice JobCreated(j3) ahead of JobCreated(j2)
                    // remains a valid causal order and replays identically.
                    let mut concurrent = accepted.clone();
                    let j3_ev = concurrent.remove(len - 2);
                    concurrent.insert(5, j3_ev);
                    let concurrent_ids: Vec<EventId> =
                        concurrent.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&concurrent_ids));
                    let replayed = ExecutionState::replay(&concurrent);
                    assert!(replayed.is_ok());
                    if let Ok(replayed_st) = replayed {
                        assert_eq!(
                            StateFingerprint::from_view(&replayed_st.view()),
                            StateFingerprint::from_view(&st.view())
                        );
                    }

                    let snapshot = EventLogSnapshot { accepted, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 19, 24)
                });
            assert!(
                matches!(
                    checked,
                    Some(Ok(ref rep))
                        if rep.trials_passed == 24 && rep.distinct_linearizations >= 2
                ),
                "got {checked:?}"
            );
        }

        /// Regression test for sibling bug 2 (`CompositeEntered`): same-scope
        /// `SpliceAdmitted` cites every pre-splice `CompositeEntered` structural
        /// reader at the superseded revision, so pure `Fact::causes()` forbids
        /// stale post-splice ordering while preserving concurrency among
        /// same-revision readers.
        #[test]
        fn pre_splice_composite_entered_replays_confluently_under_pure_fact_causes() {
            use symbiote_event_log::CausalRecord;

            let wf = sequence(vec![CapabilityId::const_new::<8>()])
                .ok()
                .and_then(|child| build_fork_with_side_terminal(Some(child)));
            let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let c_scope = ScopeInstanceId::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let succ_j2 = EventId::try_new(2, 4).ok();
            let checked = wf
                .zip(exp_wf)
                .zip(succ_j2)
                .and_then(|((wf, exp), succ_j2)| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (
                            3,
                            1,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (1, 4, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (2, 4, succeed_cmd(j2, ctx, tag, Some(exp))),
                        (
                            4,
                            1,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: c_scope,
                                transition: TransitionId::const_new::<3>(),
                                selected_indices: vec![0],
                                entry_context_id: ctx,
                            },
                        ),
                        (1, 5, splice_cmd(ROOT_SCOPE_ID, succ_j2, RevisionId::const_new::<2>())),
                    ])
                })
                .map(|st| {
                    let accepted = st.view().event_log().accepted().to_vec();
                    let len = accepted.len();
                    let j2_created_id = accepted[5].id();
                    let enter_id = accepted[len - 2].id();
                    let splice_causes = accepted[len - 1].payload().causes();
                    assert!(splice_causes.contains(&j2_created_id));
                    assert!(splice_causes.contains(&enter_id));

                    // Swapping pre-splice CompositeEntered across same-scope SpliceAdmitted
                    // is causally forbidden under pure Fact::causes().
                    let mut invalid = accepted.clone();
                    invalid.swap(len - 2, len - 1);
                    let invalid_ids: Vec<EventId> =
                        invalid.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(!st.event_log().is_valid_causal_order(&invalid_ids));

                    // Moving concurrent pre-splice CompositeEntered ahead of JobCreated(j2)
                    // remains a valid causal order and replays identically.
                    let mut concurrent = accepted.clone();
                    let enter_ev = concurrent.remove(len - 2);
                    concurrent.insert(5, enter_ev);
                    let concurrent_ids: Vec<EventId> =
                        concurrent.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&concurrent_ids));
                    let replayed = ExecutionState::replay(&concurrent);
                    assert!(replayed.is_ok());
                    if let Ok(replayed_st) = replayed {
                        assert_eq!(
                            StateFingerprint::from_view(&replayed_st.view()),
                            StateFingerprint::from_view(&st.view())
                        );
                    }

                    let snapshot = EventLogSnapshot { accepted, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 29, 24)
                });
            assert!(
                matches!(
                    checked,
                    Some(Ok(ref rep))
                        if rep.trials_passed == 24 && rep.distinct_linearizations >= 2
                ),
                "got {checked:?}"
            );
        }

        /// Regression test for sibling bug 3: concurrent `LateNotificationRecorded`
        /// facts on the same terminal `Job` replay cleanly under `Fact::causes()`
        /// and converge to identical canonical `EventId` order in
        /// `ExecutionView::late_notifications`.
        #[test]
        fn concurrent_late_notifications_converge_to_identical_view() {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let checked = wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::ReportFailure { job: j1, reason: FailureKind::TimedOut }),
                        (
                            2,
                            2,
                            Command::RecordLateNotification {
                                job: j1,
                                detail: "late-1".to_owned(),
                            },
                        ),
                        (
                            3,
                            1,
                            Command::RecordLateNotification {
                                job: j1,
                                detail: "late-2".to_owned(),
                            },
                        ),
                    ])
                })
                .map(|st| {
                    let orig = st.view().event_log().accepted().to_vec();
                    let mut swapped = orig.clone();
                    let len = swapped.len();
                    let l1 = orig[len - 2].id();
                    let l2 = orig[len - 1].id();
                    swapped.swap(len - 2, len - 1);
                    let ids: Vec<EventId> =
                        swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&ids));
                    let r1 = ExecutionState::replay(&orig);
                    let r2 = ExecutionState::replay(&swapped);
                    assert_eq!(
                        r1.as_ref().map(|s| s.view().late_notifications(j1).to_vec()),
                        Ok(vec![l1, l2])
                    );
                    assert_eq!(
                        r2.as_ref().map(|s| s.view().late_notifications(j1).to_vec()),
                        Ok(vec![l1, l2])
                    );
                    let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                    let report = verify_replay_confluence(&snapshot, 31, 16);
                    (report, l1, l2)
                });
            assert!(matches!(
                checked,
                Some((Ok(ref rep), l1, l2))
                    if rep.trials_passed == 16
                        && rep.distinct_linearizations >= 2
                        && rep.fingerprint.late_notifications.get(&j1) == Some(&vec![l1, l2])
            ));
        }

        #[test]
        fn splice_rejected_after_concurrent_overflow_replays_confluently() {
            let wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok();
            let half_plus = (symbiote_petri::MAX_PLACES / 2) + 2;
            let exp_a = sequence(vec![CapabilityId::const_new::<10>(); half_plus]).ok();
            let exp_b = sequence(vec![CapabilityId::const_new::<11>(); half_plus]).ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let succ_j2 = EventId::try_new(2, 4).ok();
            let succ_j3 = EventId::try_new(2, 6).ok();

            let checked = wf
                .zip(exp_a.zip(exp_b))
                .zip(succ_j2.zip(succ_j3))
                .and_then(|((wf, (exp_a, exp_b)), (succ_j2, succ_j3))| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (
                            1,
                            4,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (
                            1,
                            5,
                            create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0]),
                        ),
                        (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (2, 4, succeed_cmd(j2, ctx, tag, Some(exp_a))),
                        (2, 5, Command::MarkRunning { job: j3 }),
                        (2, 6, succeed_cmd(j3, ctx, tag, Some(exp_b))),
                        (1, 8, splice_cmd(ROOT_SCOPE_ID, succ_j2, RevisionId::const_new::<2>())),
                        (1, 9, reject_splice_cmd(ROOT_SCOPE_ID, succ_j3)),
                    ])
                })
                .map(|st| {
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    verify_replay_confluence(&snapshot, 17, 16)
                });
            assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
        }

        #[test]
        fn splice_rejected_before_same_scope_splice_and_concurrent_rejections_replay_confluently() {
            // Three parallel branches:
            // - branch 1 (t2) proposes an oversized expansion rejected at rev 1
            // - branch 2 (t3) proposes an oversized expansion rejected at rev 1 (concurrent with branch 1!)
            // - branch 3 (t4) proposes a small expansion admitted at rev 2 (must cite both rejections!)
            let wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![
                    CapabilityId::const_new::<2>(),
                    CapabilityId::const_new::<3>(),
                    CapabilityId::const_new::<4>(),
                ],
                CapabilityId::const_new::<5>(),
            )
            .ok();
            let oversized_1 =
                sequence(vec![CapabilityId::const_new::<10>(); symbiote_petri::MAX_PLACES - 1])
                    .ok();
            let oversized_2 =
                sequence(vec![CapabilityId::const_new::<11>(); symbiote_petri::MAX_PLACES - 1])
                    .ok();
            let small = sequence(vec![CapabilityId::const_new::<12>()]).ok();
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let j4 = JobId::const_new::<4>();
            let succ_j2 = EventId::try_new(2, 4).ok();
            let succ_j3 = EventId::try_new(2, 6).ok();
            let succ_j4 = EventId::try_new(2, 8).ok();

            let checked = wf
                .zip(oversized_1.zip(oversized_2).zip(small))
                .zip(succ_j2.zip(succ_j3).zip(succ_j4))
                .and_then(|((wf, ((ov1, ov2), small)), ((s2, s3), s4))| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (
                            1,
                            4,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (
                            1,
                            5,
                            create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0]),
                        ),
                        (
                            1,
                            6,
                            create_cmd(ROOT_SCOPE_ID, j4, TransitionId::const_new::<4>(), vec![0]),
                        ),
                        (1, 7, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (1, 8, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (1, 9, Command::SubmitJob { job: j4, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (2, 4, succeed_cmd(j2, ctx, tag, Some(ov1))),
                        (2, 5, Command::MarkRunning { job: j3 }),
                        (2, 6, succeed_cmd(j3, ctx, tag, Some(ov2))),
                        (2, 7, Command::MarkRunning { job: j4 }),
                        (2, 8, succeed_cmd(j4, ctx, tag, Some(small))),
                        // Two concurrent SpliceRejected from distinct producers at rev 1:
                        (3, 1, reject_splice_cmd(ROOT_SCOPE_ID, s2)),
                        (4, 1, reject_splice_cmd(ROOT_SCOPE_ID, s3)),
                        // Followed by SpliceAdmitted at rev 2 in the same scope:
                        (1, 10, splice_cmd(ROOT_SCOPE_ID, s4, RevisionId::const_new::<2>())),
                    ])
                })
                .map(|st| {
                    let orig = st.view().event_log().accepted().to_vec();
                    // Explicitly swap the two concurrent SpliceRejected events and verify
                    // pure Fact::causes() replay produces an identical StateFingerprint.
                    let mut swapped = orig.clone();
                    let len = swapped.len();
                    swapped.swap(len - 3, len - 2);
                    let swapped_ids: Vec<EventId> =
                        swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&swapped_ids));
                    let replayed_swapped = ExecutionState::replay(&swapped);
                    assert!(replayed_swapped.is_ok());
                    if let Ok(replayed_st) = replayed_swapped {
                        assert_eq!(
                            StateFingerprint::from_view(&replayed_st.view()),
                            StateFingerprint::from_view(&st.view())
                        );
                    }

                    let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 23, 24)
                });
            assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 24));
        }

        fn build_concurrent_exit_workflow()
        -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
            use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let t1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let t2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok()?;
            let t3 = Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2, t3]).ok()?;
            WorkflowNet::try_new(net, p1, p4, vec![]).ok()
        }

        fn build_concurrent_shared_guarded_place_workflow()
        -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
            use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
            let child = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
            let t1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let t2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok()?;
            let t3 = Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )
            .ok()?;
            let t4 = Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, Some(GuardTag::const_new::<1>()))],
                vec![p5],
                CapabilityId::const_new::<4>(),
            )
            .ok()?;
            let t5 = Transition::try_composite(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p4, Some(GuardTag::const_new::<2>()))],
                vec![p6],
                child,
            )
            .ok()?;
            let net =
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4, t5]).ok()?;
            WorkflowNet::try_new(net, p1, p5, vec![p6]).ok()
        }

        #[test]
        fn concurrent_same_place_root_exit_writes_converge_canonically() {
            let wf = build_concurrent_exit_workflow();
            let ctx1 = ContextId::const_new::<1>();
            let ctx2 = ContextId::const_new::<2>();
            let tag1 = GuardTag::const_new::<1>();
            let tag2 = GuardTag::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let checked = wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx1,
                                entry_outcome: tag1,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx1, tag1, None)),
                        (
                            1,
                            4,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (
                            1,
                            5,
                            create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0]),
                        ),
                        (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (3, 1, Command::MarkRunning { job: j3 }),
                        (2, 4, succeed_cmd(j2, ctx1, tag1, None)),
                        (3, 2, succeed_cmd(j3, ctx2, tag2, None)),
                    ])
                })
                .map(|st| {
                    let orig = st.view().event_log().accepted().to_vec();
                    let mut swapped = orig.clone();
                    let len = swapped.len();
                    swapped.swap(len - 2, len - 1);
                    let swapped_ids: Vec<EventId> =
                        swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                    let r1 = ExecutionState::replay(&orig);
                    let r2 = ExecutionState::replay(&swapped);
                    assert!(r1.is_ok() && r2.is_ok());
                    if let (Ok(s1), Ok(s2)) = (r1, r2) {
                        assert_eq!(s1.view().root_exit_tokens().len(), 2);
                        assert_eq!(s1.view().root_exit_tokens(), s2.view().root_exit_tokens());
                        assert_eq!(
                            StateFingerprint::from_view(&s1.view()),
                            StateFingerprint::from_view(&s2.view())
                        );
                    }
                    let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 41, 16)
                });
            assert!(matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 16
                        && rep.distinct_linearizations >= 2
                        && rep.fingerprint.root_exit_tokens.len() == 2
            ));
        }

        #[test]
        fn concurrent_same_place_internal_writes_converge_ready_transitions_and_markings() {
            let wf = build_concurrent_shared_guarded_place_workflow();
            let ctx1 = ContextId::const_new::<1>();
            let ctx2 = ContextId::const_new::<2>();
            let tag1 = GuardTag::const_new::<1>();
            let tag2 = GuardTag::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let checked = wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx1,
                                entry_outcome: tag1,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx1, tag1, None)),
                        (
                            1,
                            4,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (
                            1,
                            5,
                            create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0]),
                        ),
                        (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (3, 1, Command::MarkRunning { job: j3 }),
                        (2, 4, succeed_cmd(j2, ctx1, tag1, None)),
                        (3, 2, succeed_cmd(j3, ctx2, tag2, None)),
                    ])
                })
                .map(|st| {
                    let orig = st.view().event_log().accepted().to_vec();
                    let mut swapped = orig.clone();
                    let len = swapped.len();
                    swapped.swap(len - 2, len - 1);
                    let swapped_ids: Vec<EventId> =
                        swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                    let r1 = ExecutionState::replay(&orig);
                    let r2 = ExecutionState::replay(&swapped);
                    assert!(r1.is_ok() && r2.is_ok());
                    if let (Ok(s1), Ok(s2)) = (r1, r2) {
                        assert_eq!(s1.view().ready_atomic_transitions().len(), 1);
                        assert_eq!(s1.view().ready_composite_entries().len(), 1);
                        assert_eq!(
                            StateFingerprint::from_view(&s1.view()),
                            StateFingerprint::from_view(&s2.view())
                        );
                    }
                    let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 43, 16)
                });
            assert!(matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 16
                        && rep.distinct_linearizations >= 2
                        && rep.fingerprint.ready_atomic_transitions.len() == 1
                        && rep.fingerprint.ready_composite_entries.len() == 1
            ));
        }

        #[test]
        fn concurrent_same_place_child_composite_exit_writes_converge_canonically() {
            let wf = build_concurrent_exit_workflow().and_then(|c| composite_step(c).ok());
            let ctx1 = ContextId::const_new::<1>();
            let ctx2 = ContextId::const_new::<2>();
            let tag1 = GuardTag::const_new::<1>();
            let tag2 = GuardTag::const_new::<2>();
            let c_scope = ScopeInstanceId::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let checked = wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx1,
                                entry_outcome: tag1,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: c_scope,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                                entry_context_id: ctx1,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx1, tag1, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                        (1, 7, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (1, 8, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (3, 1, Command::MarkRunning { job: j3 }),
                        (2, 4, succeed_cmd(j2, ctx1, tag1, None)),
                        (3, 2, succeed_cmd(j3, ctx2, tag2, None)),
                    ])
                })
                .map(|st| {
                    let orig = st.view().event_log().accepted().to_vec();
                    let mut swapped = orig.clone();
                    let len = swapped.len();
                    swapped.swap(len - 2, len - 1);
                    let swapped_ids: Vec<EventId> =
                        swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                    let r1 = ExecutionState::replay(&orig);
                    let r2 = ExecutionState::replay(&swapped);
                    assert!(r1.is_ok() && r2.is_ok());
                    if let (Ok(s1), Ok(s2)) = (r1, r2) {
                        assert_eq!(s1.view().ready_composite_exits(), vec![(c_scope, 0)]);
                        assert_eq!(
                            StateFingerprint::from_view(&s1.view()),
                            StateFingerprint::from_view(&s2.view())
                        );
                    }
                    let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 45, 16)
                });
            assert!(matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 16
                        && rep.distinct_linearizations >= 2
                        && rep.fingerprint.ready_composite_exits == vec![(c_scope, 0)]
            ));
        }

        #[test]
        fn concurrent_same_place_unmatched_guarded_tokens_converge_indices_and_order() {
            let wf = build_concurrent_shared_guarded_place_workflow();
            let ctx1 = ContextId::const_new::<1>();
            let ctx2 = ContextId::const_new::<2>();
            let entry_tag = GuardTag::const_new::<1>();
            let unmatched_a = GuardTag::const_new::<3>();
            let unmatched_b = GuardTag::const_new::<4>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let checked = wf
                .and_then(|wf| {
                    apply_seq(vec![
                        (
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx1,
                                entry_outcome: entry_tag,
                                run_salt: None,
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx1, entry_tag, None)),
                        (
                            1,
                            4,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (
                            1,
                            5,
                            create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0]),
                        ),
                        (1, 6, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                        (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                        (2, 3, Command::MarkRunning { job: j2 }),
                        (3, 1, Command::MarkRunning { job: j3 }),
                        (2, 4, succeed_cmd(j2, ctx1, unmatched_a, None)),
                        (3, 2, succeed_cmd(j3, ctx2, unmatched_b, None)),
                    ])
                })
                .map(|st| {
                    let orig = st.view().event_log().accepted().to_vec();
                    let mut swapped = orig.clone();
                    let len = swapped.len();
                    swapped.swap(len - 2, len - 1);
                    let swapped_ids: Vec<EventId> =
                        swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                    assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                    let r1 = ExecutionState::replay(&orig);
                    let r2 = ExecutionState::replay(&swapped);
                    assert!(r1.is_ok() && r2.is_ok());
                    if let (Ok(s1), Ok(s2)) = (r1, r2) {
                        assert_eq!(s1.view().unmatched_guarded_tokens().len(), 2);
                        assert_eq!(
                            StateFingerprint::from_view(&s1.view()),
                            StateFingerprint::from_view(&s2.view())
                        );
                    }
                    let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                    verify_replay_confluence(&snapshot, 47, 16)
                });
            assert!(matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 16
                        && rep.distinct_linearizations >= 2
                        && rep.fingerprint.unmatched_guarded_tokens.len() == 2
            ));
        }

        fn build_composite_entry_rejected_confluence_workflow()
        -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
            use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

            let nested_rejected = sequence(vec![CapabilityId::const_new::<99>()]).ok()?;
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
            let p7 = PlaceId::const_new::<7>();
            let p8 = PlaceId::const_new::<8>();
            let p9 = PlaceId::const_new::<9>();
            let p10 = PlaceId::const_new::<10>();
            let p11 = PlaceId::const_new::<11>();
            let transitions = vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3, p11, p10, p6],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p7],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?,
                Transition::try_composite(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p8],
                    nested_rejected,
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p6, None)],
                    vec![p9],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<5>(),
                    vec![InputPort::dependency(p10, None)],
                    vec![p5],
                    CapabilityId::const_new::<5>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<6>(),
                    vec![InputPort::dependency(p11, None)],
                    vec![p4],
                    CapabilityId::const_new::<6>(),
                )
                .ok()?,
            ];
            let child_net =
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10, p11], transitions)
                    .ok()?;
            let child_wf = WorkflowNet::try_new(child_net, p1, p2, vec![p7, p8, p9]).ok()?;
            composite_step(child_wf).ok()
        }

        fn build_composite_entry_rejected_confluence_state(
            store: &ContextStore<u64>,
            ctx: ContextId,
            ctx_left: ContextId,
            ctx_right: ContextId,
        ) -> Option<ExecutionState> {
            let wf = build_composite_entry_rejected_confluence_workflow()?;
            let splice_wf = sequence(vec![CapabilityId::const_new::<4>()]).ok()?;
            let splice_source = EventId::try_new(2, 8).ok()?;
            let tag = GuardTag::const_new::<1>();
            let c_scope = ScopeInstanceId::const_new::<2>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let j4 = JobId::const_new::<4>();
            let j5 = JobId::const_new::<5>();
            let start = Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ctx,
                entry_outcome: tag,
                run_salt: None,
            };
            let enter = Command::EnterComposite {
                parent_scope: ROOT_SCOPE_ID,
                child_scope: c_scope,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
                entry_context_id: ctx,
            };
            let exit = Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 };
            let reject = Command::RejectCompositeEntry {
                parent_scope: c_scope,
                transition: TransitionId::const_new::<3>(),
                selected_indices: vec![0, 0],
                reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
            };
            apply_seq_with_contexts(
                vec![
                    (1, 1, start),
                    (1, 2, enter),
                    (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                    (1, 4, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    // Two genuinely divergent branches: 129 + 128 = 257 > MAX_CONTEXT_ITEMS.
                    (1, 5, create_cmd(c_scope, j5, TransitionId::const_new::<6>(), vec![0])),
                    (1, 6, Command::SubmitJob { job: j5, deadline_epoch_ms: None }),
                    (2, 3, Command::MarkRunning { job: j5 }),
                    (2, 4, succeed_cmd(j5, ctx_left, tag, None)),
                    (1, 7, create_cmd(c_scope, j4, TransitionId::const_new::<5>(), vec![0])),
                    (1, 8, Command::SubmitJob { job: j4, deadline_epoch_ms: None }),
                    (2, 5, Command::MarkRunning { job: j4 }),
                    (2, 6, succeed_cmd(j4, ctx_right, tag, None)),
                    // Interleave CompositeExited, CompositeEntryRejected, JobCreated, and SpliceAdmitted
                    // in the same child scope so pure Fact::causes() explores multiple linearizations.
                    (1, 9, exit),
                    (1, 10, reject),
                    (1, 11, create_cmd(c_scope, j3, TransitionId::const_new::<4>(), vec![0])),
                    (1, 12, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 13, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                    (2, 7, Command::MarkRunning { job: j2 }),
                    (2, 8, succeed_cmd(j2, ctx, tag, Some(splice_wf))),
                    (1, 14, splice_cmd(c_scope, splice_source, RevisionId::const_new::<2>())),
                ],
                store,
            )
        }

        #[test]
        fn composite_entry_rejected_replays_confluently_across_splice_exit_and_job_created() {
            let mut store = ContextStore::<u64>::new();
            let ctx = store.intern(Context::empty()).ok();
            let ctx_left =
                Context::try_new((1u64..=129).collect()).ok().and_then(|c| store.intern(c).ok());
            let ctx_right = Context::try_new((1001u64..=1128).collect())
                .ok()
                .and_then(|c| store.intern(c).ok());
            let checked = ctx
                .zip(ctx_left)
                .zip(ctx_right)
                .and_then(|((ctx, ctx_left), ctx_right)| {
                    build_composite_entry_rejected_confluence_state(
                        &store, ctx, ctx_left, ctx_right,
                    )
                })
                .map(|st| {
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    crate::verify_replay_confluence_with_contexts(&snapshot, &store, 53, 32)
                });
            assert!(matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 32
                        && rep.distinct_linearizations >= 4
                        && rep.fingerprint.scope_rollup.len() == 2
                        && rep.fingerprint.scope_rollup[1].revision == RevisionId::const_new::<2>()
                        && rep.fingerprint.scope_rollup[1].output_state.is_returned()
                        && rep.fingerprint.ready_composite_entries.is_empty()
            ));
        }

        #[test]
        fn distinguishes_histories_differing_only_by_retry_evidence_event_id() {
            let build_in_doubt_history = |evidence_seq: u64| -> Option<ExecutionState> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let job = JobId::const_new::<1>();
                let evidence = RetrySafetyEvidence::typed_semantics(
                    symbiote_kernel::RetryWitnessId::const_new::<7>(),
                );
                let mut state = ExecutionState::new();
                for (prod, seq, cmd) in [
                    (
                        1u16,
                        1u64,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (1, 3, Command::SubmitJob { job, deadline_epoch_ms: None }),
                    (2, 1, Command::MarkInDoubt { job }),
                    (2, evidence_seq, Command::RecordRetryEvidence { job, evidence }),
                ] {
                    let eid = EventId::try_new(prod, seq).ok()?;
                    drop(state.apply(Proposal::new(eid, cmd)).ok()?);
                }
                Some(state)
            };

            let res = build_in_doubt_history(10).zip(build_in_doubt_history(11)).and_then(
                |(mut hist_a, mut hist_b)| {
                    let fp_a = StateFingerprint::from_view(&hist_a.view());
                    let fp_b = StateFingerprint::from_view(&hist_b.view());
                    let mismatch = check_fingerprint_match(&fp_a, &fp_b);

                    let retry_ev = EventId::try_new(1, 4).ok()?;
                    let ev_10 = EventId::try_new(2, 10).ok()?;
                    let retry_cmd = Command::RetryJob {
                        superseded: JobId::const_new::<1>(),
                        replacement: JobId::const_new::<2>(),
                        evidence_event: ev_10,
                    };
                    let a_retry = hist_a.apply(Proposal::new(retry_ev, retry_cmd.clone()));
                    let b_retry = hist_b.apply(Proposal::new(retry_ev, retry_cmd));
                    Some((fp_a, fp_b, mismatch, a_retry, b_retry))
                },
            );

            assert!(matches!(
                res,
                Some((
                    ref fp_a,
                    ref fp_b,
                    Err(OracleError::StateMismatch { field: "retry_evidence_events" }),
                    Ok(_),
                    Err(_),
                )) if fp_a != fp_b
            ));
        }
    }

    mod state_fingerprint {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

        use super::*;

        fn build_isolated_continuation_state(
            cap_b: CapabilityId,
            ctx_b: ContextId,
        ) -> Option<ExecutionState> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let root_wf = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5],
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p4],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None)],
                        vec![p5],
                        CapabilityId::const_new::<4>(),
                    )
                    .ok()?,
                ],
            )
            .ok()
            .and_then(|net| WorkflowNet::try_new(net, p1, p5, Vec::new()).ok())?;
            let child_a = sequence(vec![CapabilityId::const_new::<101>()]).ok()?;
            let child_b = sequence(vec![cap_b]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let ctx1 = ContextId::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let ja = JobId::const_new::<4>();
            let jb = JobId::const_new::<5>();
            let res_a = EventId::try_new(2, 4).ok()?;
            let res_b = EventId::try_new(2, 5).ok()?;

            apply_seq(vec![
                (
                    1,
                    1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: root_wf,
                        initial_context_id: ctx1,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                ),
                (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                (1, 3, Command::SubmitJob { job: j1, deadline_epoch_ms: None }),
                (2, 1, Command::MarkRunning { job: j1 }),
                (2, 2, succeed_cmd(j1, ctx1, tag, None)),
                (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                (1, 5, Command::SubmitJob { job: j2, deadline_epoch_ms: None }),
                (1, 6, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                (1, 7, Command::SubmitJob { job: j3, deadline_epoch_ms: None }),
                (2, 3, Command::MarkRunning { job: j2 }),
                (1, 8, succeed_cmd(j2, ContextId::const_new::<2>(), tag, None)),
                (1, 9, Command::MarkRunning { job: j3 }),
                (1, 10, succeed_cmd(j3, ContextId::const_new::<3>(), tag, None)),
                (1, 11, create_cmd(ROOT_SCOPE_ID, ja, TransitionId::const_new::<4>(), vec![0])),
                (1, 12, Command::SubmitJob { job: ja, deadline_epoch_ms: None }),
                (1, 13, Command::MarkRunning { job: ja }),
                (1, 14, create_cmd(ROOT_SCOPE_ID, jb, TransitionId::const_new::<4>(), vec![0])),
                (1, 15, Command::SubmitJob { job: jb, deadline_epoch_ms: None }),
                (1, 16, Command::MarkRunning { job: jb }),
                (2, 4, succeed_cmd(ja, ContextId::const_new::<10>(), tag, Some(child_a))),
                (2, 5, succeed_cmd(jb, ctx_b, tag, Some(child_b))),
                (1, 17, splice_cmd(ROOT_SCOPE_ID, res_a, RevisionId::const_new::<2>())),
                (1, 18, splice_cmd(ROOT_SCOPE_ID, res_b, RevisionId::const_new::<3>())),
            ])
        }

        mod from_view {
            use super::*;

            #[test]
            fn detects_isolated_continuation_capability_and_marking_changes() {
                let base = build_isolated_continuation_state(
                    CapabilityId::const_new::<102>(),
                    ContextId::const_new::<20>(),
                );
                let alt_cap = build_isolated_continuation_state(
                    CapabilityId::const_new::<103>(),
                    ContextId::const_new::<20>(),
                );
                let alt_ctx = build_isolated_continuation_state(
                    CapabilityId::const_new::<102>(),
                    ContextId::const_new::<21>(),
                );
                let checked = base.zip(alt_cap).zip(alt_ctx).map(|((base, alt_cap), alt_ctx)| {
                    let fp_base = StateFingerprint::from_view(&base.view());
                    let fp_alt_cap = StateFingerprint::from_view(&alt_cap.view());
                    let fp_alt_ctx = StateFingerprint::from_view(&alt_ctx.view());

                    assert_eq!(
                        fp_base.scope_continuations.get(&ROOT_SCOPE_ID).map(Vec::len),
                        Some(1)
                    );
                    assert_eq!(
                        fp_base.scope_continuation_markings.get(&ROOT_SCOPE_ID).map(Vec::len),
                        Some(1)
                    );
                    assert_eq!(fp_base.scope_workflows, fp_alt_cap.scope_workflows);
                    assert_eq!(fp_base.scope_markings, fp_alt_cap.scope_markings);
                    assert_ne!(fp_base, fp_alt_cap);
                    assert_eq!(
                        check_fingerprint_match(&fp_base, &fp_alt_cap),
                        Err(OracleError::StateMismatch { field: "scope_continuations" })
                    );

                    assert_eq!(fp_base.scope_workflows, fp_alt_ctx.scope_workflows);
                    assert_eq!(fp_base.scope_markings, fp_alt_ctx.scope_markings);
                    assert_eq!(fp_base.scope_continuations, fp_alt_ctx.scope_continuations);
                    assert_ne!(fp_base, fp_alt_ctx);
                    assert_eq!(
                        check_fingerprint_match(&fp_base, &fp_alt_ctx),
                        Err(OracleError::StateMismatch { field: "scope_continuation_markings" })
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_atlas::fan_out_join;
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::EventLogSnapshot;
    use symbiote_scheduler::Capacity;

    use super::{
        StateFingerprint, check_disjoint_event_ids, check_fingerprint_match, check_step_invariants,
        verify_replay_confluence,
    };

    mod state_fingerprint {
        use symbiote_atlas::sequence;
        use symbiote_kernel::RevisionId;
        use symbiote_petri::{InputPort, Marking, PetriNet, PlaceId, Transition, WorkflowNet};

        use super::*;

        fn build_three_branch_root_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5, p6],
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3, p6],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p4],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<5>(),
                        vec![InputPort::dependency(p6, None)],
                        vec![p4],
                        CapabilityId::const_new::<5>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None)],
                        vec![p5],
                        CapabilityId::const_new::<4>(),
                    )
                    .ok()?,
                ],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
        }

        fn build_two_continuation_state(
            first_cap_raw: u16,
            second_cap_raw: u16,
            first_ctx_raw: u64,
            second_ctx_raw: u64,
        ) -> Option<ExecutionState> {
            let root_wf = build_three_branch_root_workflow()?;
            let child_root = sequence(vec![CapabilityId::const_new::<50>()]).ok()?;
            let child_first = sequence(vec![CapabilityId::try_new(first_cap_raw).ok()?]).ok()?;
            let child_second = sequence(vec![CapabilityId::try_new(second_cap_raw).ok()?]).ok()?;
            let first_ctx = ContextId::try_new(first_ctx_raw).ok()?;
            let second_ctx = ContextId::try_new(second_ctx_raw).ok()?;
            let tag = GuardTag::const_new::<1>();
            let ctx1 = ContextId::const_new::<1>();
            let mut st = ExecutionState::new();
            let mut seq = 1u64;
            let mut apply_one = |cmd: Command| -> Option<EventId> {
                let eid = EventId::try_new(1, seq).ok()?;
                seq += 1;
                st.apply(Proposal::new(eid, cmd)).ok().map(|a| a.id())
            };
            let _ = apply_one(Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: root_wf,
                initial_context_id: ctx1,
                entry_outcome: tag,
                run_salt: None,
            })?;
            for (job, tr, ctx) in [
                (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx1),
                (
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    ContextId::const_new::<2>(),
                ),
                (
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<3>(),
                    ContextId::const_new::<3>(),
                ),
                (
                    JobId::const_new::<7>(),
                    TransitionId::const_new::<5>(),
                    ContextId::const_new::<4>(),
                ),
            ] {
                let _ = apply_one(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition: tr,
                    selected_indices: vec![0],
                })?;
                let _ = apply_one(Command::SubmitJob { job, deadline_epoch_ms: None })?;
                let _ = apply_one(Command::MarkRunning { job })?;
                let _ = apply_one(Command::ReportSuccess {
                    job,
                    outcome: tag,
                    output_context_id: ctx,
                    proposed_expansion: None,
                })?;
            }
            let job_root = JobId::const_new::<4>();
            let job_first = JobId::const_new::<5>();
            let job_second = JobId::const_new::<6>();
            for job in [job_root, job_first, job_second] {
                let _ = apply_one(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0],
                })?;
                let _ = apply_one(Command::SubmitJob { job, deadline_epoch_ms: None })?;
                let _ = apply_one(Command::MarkRunning { job })?;
            }
            let res_root = apply_one(Command::ReportSuccess {
                job: job_root,
                outcome: tag,
                output_context_id: ContextId::const_new::<10>(),
                proposed_expansion: Some(child_root),
            })?;
            let res_first = apply_one(Command::ReportSuccess {
                job: job_first,
                outcome: tag,
                output_context_id: first_ctx,
                proposed_expansion: Some(child_first),
            })?;
            let res_second = apply_one(Command::ReportSuccess {
                job: job_second,
                outcome: tag,
                output_context_id: second_ctx,
                proposed_expansion: Some(child_second),
            })?;
            for (src, rev) in [
                (res_root, RevisionId::const_new::<2>()),
                (res_first, RevisionId::const_new::<3>()),
                (res_second, RevisionId::const_new::<4>()),
            ] {
                let _ = apply_one(Command::AdmitSplice {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: src,
                    new_revision: rev,
                })?;
            }
            Some(st)
        }

        mod from_view {
            use super::*;

            proptest! {
                #[test]
                fn distinguishes_distinct_isolated_continuation_capabilities_and_contexts(
                    lhs_first_cap in 100u16..=200,
                    rhs_first_cap in 100u16..=200,
                    lhs_second_cap in 201u16..=300,
                    rhs_second_cap in 201u16..=300,
                    lhs_first_ctx in 20u64..=80,
                    rhs_first_ctx in 20u64..=80,
                    lhs_second_ctx in 81u64..=140,
                    rhs_second_ctx in 81u64..=140,
                ) {
                    let st_lhs = build_two_continuation_state(
                        lhs_first_cap,
                        lhs_second_cap,
                        lhs_first_ctx,
                        lhs_second_ctx,
                    );
                    let st_rhs = build_two_continuation_state(
                        rhs_first_cap,
                        rhs_second_cap,
                        rhs_first_ctx,
                        rhs_second_ctx,
                    );
                    prop_assert!(st_lhs.is_some());
                    prop_assert!(st_rhs.is_some());
                    if let (Some(st_lhs), Some(st_rhs)) = (st_lhs, st_rhs) {
                        let view_lhs = st_lhs.view();
                        let view_rhs = st_rhs.view();
                        let fp_lhs = StateFingerprint::from_view(&view_lhs);
                        let fp_rhs = StateFingerprint::from_view(&view_rhs);

                        for (view, fp) in [(&view_lhs, &fp_lhs), (&view_rhs, &fp_rhs)] {
                            let raw_conts = view.scope_continuations(ROOT_SCOPE_ID);
                            let expected_conts: Vec<(RevisionId, WorkflowNet<CapabilityId, GuardTag>)> =
                                raw_conts.iter().map(|&(rev, wf)| (rev, wf.clone())).collect();
                            let expected_markings: Vec<(RevisionId, Marking<symbiote_kernel::KernelToken>)> =
                                raw_conts
                                    .iter()
                                    .filter_map(|&(rev, _)| {
                                        view.scope_continuation_marking(ROOT_SCOPE_ID, rev)
                                            .map(|marking| (rev, marking.clone()))
                                    })
                                    .collect();
                            prop_assert_eq!(expected_conts.len(), 2);
                            prop_assert_eq!(expected_conts[0].0, RevisionId::const_new::<3>());
                            prop_assert_eq!(expected_conts[1].0, RevisionId::const_new::<4>());
                            prop_assert_ne!(&expected_conts[0].1, &expected_conts[1].1);
                            prop_assert_eq!(expected_markings.len(), 2);
                            prop_assert_eq!(expected_markings[0].0, RevisionId::const_new::<3>());
                            prop_assert_eq!(expected_markings[1].0, RevisionId::const_new::<4>());
                            prop_assert_ne!(&expected_markings[0].1, &expected_markings[1].1);
                            prop_assert_eq!(
                                fp.scope_continuations.get(&ROOT_SCOPE_ID),
                                Some(&expected_conts)
                            );
                            prop_assert_eq!(
                                fp.scope_continuation_markings.get(&ROOT_SCOPE_ID),
                                Some(&expected_markings)
                            );
                        }

                        let same_caps =
                            lhs_first_cap == rhs_first_cap && lhs_second_cap == rhs_second_cap;
                        let same_ctxs =
                            lhs_first_ctx == rhs_first_ctx && lhs_second_ctx == rhs_second_ctx;
                        prop_assert_eq!(
                            check_fingerprint_match(&fp_lhs, &fp_rhs).is_ok(),
                            same_caps && same_ctxs
                        );
                    }
                }
            }
        }
    }

    mod check_disjoint_event_ids {
        use super::*;

        proptest! {
            #[test]
            fn rejects_if_and_only_if_sets_intersect(
                acc in prop::collection::vec(1u64..=16, 0..=8),
                rej in prop::collection::vec(1u64..=16, 0..=8),
            ) {
                let acc_ids: Vec<EventId> =
                    acc.iter().filter_map(|&s| EventId::try_new(1, s).ok()).collect();
                let rej_ids: Vec<EventId> =
                    rej.iter().filter_map(|&s| EventId::try_new(1, s).ok()).collect();
                let overlaps = rej_ids.iter().any(|id| acc_ids.contains(id));
                prop_assert_eq!(check_disjoint_event_ids(&acc_ids, &rej_ids).is_err(), overlaps);
            }
        }
    }

    mod check_fingerprint_match {
        use std::collections::BTreeMap;

        use symbiote_atlas::sequence;
        use symbiote_kernel::{KernelToken, RevisionId};
        use symbiote_petri::{Marking, PlaceId};

        use super::super::OracleError;
        use super::*;

        fn build_fingerprint(
            admission_count: usize,
            is_root_exited: bool,
            has_late: bool,
            cont_cap: u16,
            mark_ctx: u64,
        ) -> Option<StateFingerprint> {
            let eid = EventId::try_new(1, 1).ok()?;
            let mut late_notifications = BTreeMap::new();
            if has_late {
                drop(late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
            }
            let mut scope_continuations = BTreeMap::new();
            if cont_cap > 0 {
                let cap = CapabilityId::try_new(cont_cap).ok()?;
                let wf = sequence(vec![cap]).ok()?;
                drop(
                    scope_continuations
                        .insert(ROOT_SCOPE_ID, vec![(RevisionId::const_new::<2>(), wf)]),
                );
            }
            let mut scope_continuation_markings = BTreeMap::new();
            if mark_ctx > 0 {
                let ctx = ContextId::try_new(mark_ctx).ok()?;
                let marking = Marking::with_token(
                    PlaceId::const_new::<1>(),
                    KernelToken::new(eid, ctx, GuardTag::const_new::<1>()),
                );
                drop(
                    scope_continuation_markings
                        .insert(ROOT_SCOPE_ID, vec![(RevisionId::const_new::<2>(), marking)]),
                );
            }
            Some(StateFingerprint {
                session_id: None,
                admission_count,
                is_root_exited,
                root_exit_tokens: Vec::new(),
                scope_rollup: Vec::new(),
                created_jobs: Vec::new(),
                ready_atomic_transitions: Vec::new(),
                ready_composite_entries: Vec::new(),
                ready_composite_exits: Vec::new(),
                pending_expansions: Vec::new(),
                unmatched_guarded_tokens: Vec::new(),
                scope_markings: BTreeMap::new(),
                scope_workflows: BTreeMap::new(),
                scope_continuations,
                scope_continuation_markings,
                jobs: BTreeMap::new(),
                late_notifications,
                retry_evidence_events: BTreeMap::new(),
            })
        }

        fn build_two_revision_continuation_fingerprint(
            first_cap: u16,
            second_cap: u16,
            first_ctx: u64,
            second_ctx: u64,
        ) -> Option<StateFingerprint> {
            let mut fp = build_fingerprint(1, false, false, 0, 0)?;
            let eid1 = EventId::try_new(1, 1).ok()?;
            let eid2 = EventId::try_new(1, 2).ok()?;
            let rev2 = RevisionId::const_new::<2>();
            let rev3 = RevisionId::const_new::<3>();
            let wf1 = sequence(vec![CapabilityId::try_new(first_cap).ok()?]).ok()?;
            let wf2 = sequence(vec![CapabilityId::try_new(second_cap).ok()?]).ok()?;
            drop(fp.scope_continuations.insert(ROOT_SCOPE_ID, vec![(rev2, wf1), (rev3, wf2)]));
            let m1 = Marking::with_token(
                PlaceId::const_new::<1>(),
                KernelToken::new(
                    eid1,
                    ContextId::try_new(first_ctx).ok()?,
                    GuardTag::const_new::<1>(),
                ),
            );
            let m2 = Marking::with_token(
                PlaceId::const_new::<1>(),
                KernelToken::new(
                    eid2,
                    ContextId::try_new(second_ctx).ok()?,
                    GuardTag::const_new::<1>(),
                ),
            );
            drop(
                fp.scope_continuation_markings.insert(ROOT_SCOPE_ID, vec![(rev2, m1), (rev3, m2)]),
            );
            Some(fp)
        }

        proptest! {
            #[test]
            fn matches_equality_on_admission_and_exit_flags(
                a_adm in 0usize..=8,
                b_adm in 0usize..=8,
                a_exit in any::<bool>(),
                b_exit in any::<bool>(),
                a_late in any::<bool>(),
                b_late in any::<bool>(),
                a_cont in 0u16..=2,
                b_cont in 0u16..=2,
                a_mark in 0u64..=2,
                b_mark in 0u64..=2,
            ) {
                let lhs = build_fingerprint(a_adm, a_exit, a_late, a_cont, a_mark);
                let rhs = build_fingerprint(b_adm, b_exit, b_late, b_cont, b_mark);
                prop_assert!(lhs.is_some());
                prop_assert!(rhs.is_some());
                if let (Some(lhs), Some(rhs)) = (lhs, rhs) {
                    prop_assert_eq!(check_fingerprint_match(&lhs, &rhs).is_ok(), lhs == rhs);
                }
            }

            #[test]
            fn detects_scope_continuation_and_marking_mismatches(
                first_cap in 1u16..=4,
                lhs_second_cap in 11u16..=13,
                rhs_second_cap in 11u16..=13,
                first_ctx in 1u64..=4,
                lhs_second_ctx in 11u64..=13,
                rhs_second_ctx in 11u64..=13,
            ) {
                let lhs = build_two_revision_continuation_fingerprint(
                    first_cap,
                    lhs_second_cap,
                    first_ctx,
                    lhs_second_ctx,
                );
                let rhs = build_two_revision_continuation_fingerprint(
                    first_cap,
                    rhs_second_cap,
                    first_ctx,
                    rhs_second_ctx,
                );
                prop_assert!(lhs.is_some());
                prop_assert!(rhs.is_some());
                if let (Some(lhs), Some(rhs)) = (lhs, rhs) {
                    let lhs_conts = lhs.scope_continuations.get(&ROOT_SCOPE_ID);
                    let rhs_conts = rhs.scope_continuations.get(&ROOT_SCOPE_ID);
                    let lhs_marks = lhs.scope_continuation_markings.get(&ROOT_SCOPE_ID);
                    let rhs_marks = rhs.scope_continuation_markings.get(&ROOT_SCOPE_ID);
                    prop_assert_eq!(lhs_conts.map(Vec::len), Some(2));
                    prop_assert_eq!(rhs_conts.map(Vec::len), Some(2));
                    prop_assert_eq!(
                        lhs_conts.and_then(|v| v.first()),
                        rhs_conts.and_then(|v| v.first())
                    );
                    prop_assert_eq!(lhs_marks.map(Vec::len), Some(2));
                    prop_assert_eq!(rhs_marks.map(Vec::len), Some(2));
                    prop_assert_eq!(
                        lhs_marks.and_then(|v| v.first()),
                        rhs_marks.and_then(|v| v.first())
                    );
                    let expected = if lhs_second_cap != rhs_second_cap {
                        Err(OracleError::StateMismatch { field: "scope_continuations" })
                    } else if lhs_second_ctx != rhs_second_ctx {
                        Err(OracleError::StateMismatch { field: "scope_continuation_markings" })
                    } else {
                        Ok(())
                    };
                    prop_assert_eq!(check_fingerprint_match(&lhs, &rhs), expected);
                }
            }

            #[test]
            fn detects_isolated_late_notifications_mismatch(
                admission_count in 0usize..=8,
                is_root_exited in any::<bool>(),
                lhs_late_seq in 0u64..=4,
                rhs_late_seq in 0u64..=4,
            ) {
                let lhs_base = build_fingerprint(admission_count, is_root_exited, false, 1, 1);
                let rhs_base = build_fingerprint(admission_count, is_root_exited, false, 1, 1);
                let lhs_eid =
                    (lhs_late_seq > 0).then(|| EventId::try_new(1, lhs_late_seq).ok()).flatten();
                let rhs_eid =
                    (rhs_late_seq > 0).then(|| EventId::try_new(1, rhs_late_seq).ok()).flatten();
                prop_assert!(lhs_base.is_some());
                prop_assert!(rhs_base.is_some());
                prop_assert_eq!(lhs_eid.is_some(), lhs_late_seq > 0);
                prop_assert_eq!(rhs_eid.is_some(), rhs_late_seq > 0);
                if let (Some(mut lhs), Some(mut rhs)) = (lhs_base, rhs_base) {
                    if let Some(eid) = lhs_eid {
                        drop(lhs.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                    }
                    if let Some(eid) = rhs_eid {
                        drop(rhs.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                    }
                    let expected = if lhs_late_seq == rhs_late_seq {
                        Ok(())
                    } else {
                        Err(OracleError::StateMismatch { field: "late_notifications" })
                    };
                    prop_assert_eq!(check_fingerprint_match(&lhs, &rhs), expected);
                }
            }
        }
    }

    mod verify_replay_confluence {
        use super::*;

        proptest! {
            #[test]
            fn any_seed_preserves_fork_join_confluence(seed in any::<u64>()) {
                let wf = fan_out_join(
                    CapabilityId::const_new::<1>(),
                    vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                    CapabilityId::const_new::<4>(),
                );
                if let Ok(workflow) = wf {
                    let ctx = ContextId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut st = ExecutionState::new();
                    let steps = [
                        (1, 1, Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow,
                            initial_context_id: ctx,
                            entry_outcome: tag, run_salt: None,
                        }),
                        (1, 2, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        }),
                        (1, 3, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None }),
                        (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
                        (2, 2, Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        }),
                        (1, 4, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<2>(),
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0],
                        }),
                        (1, 5, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<3>(),
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                        }),
                    ];
                    for (p, s, cmd) in steps {
                        if let Ok(eid) = EventId::try_new(p, s) {
                            drop(st.apply(Proposal::new(eid, cmd)));
                        }
                    }
                    prop_assert_eq!(check_step_invariants(&st.view(), Capacity::const_new::<2>()), Ok(()));
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    let report = verify_replay_confluence(&snapshot, seed, 6);
                    prop_assert!(report.is_ok());
                    if let Ok(rep) = report {
                        prop_assert_eq!(rep.trials_passed, 6);
                    }
                }
            }
        }
    }

    mod invariant_oracle {
        use super::*;

        mod verify_replay_confluence_with_contexts {
            use symbiote_context::ContextStore;
            use symbiote_kernel::KernelError;

            use crate::{InvariantOracle, OracleError, SimSeed};

            use super::*;

            proptest! {
                #[test]
                fn preserves_seed_and_nonzero_trial_count_across_seeds(
                    seed in any::<u64>(),
                    trials in 1usize..=8,
                    include_context in any::<bool>(),
                ) {
                    let Ok(workflow) = fan_out_join(
                        CapabilityId::const_new::<1>(),
                        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                        CapabilityId::const_new::<4>(),
                    ) else {
                        return Err(TestCaseError::fail("failed to build fork_join workflow"));
                    };
                    let mut store = ContextStore::<String>::new();
                    let Ok(ctx) = store.intern(symbiote_context::Context::empty()) else {
                        return Err(TestCaseError::fail("failed to intern empty context"));
                    };
                    let tag = GuardTag::const_new::<1>();
                    let mut st = ExecutionState::new();
                    let steps = [
                        (1, 1, Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        }),
                        (1, 2, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        }),
                        (1, 3, Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                        }),
                        (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
                        (2, 2, Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        }),
                        (1, 4, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<2>(),
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0],
                        }),
                        (1, 5, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<3>(),
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                        }),
                    ];
                    for (p, s, cmd) in steps {
                        let Ok(eid) = EventId::try_new(p, s) else {
                            return Err(TestCaseError::fail("invalid EventId"));
                        };
                        prop_assert!(st.apply_with_contexts(Proposal::new(eid, cmd), &store).is_ok());
                    }
                    let snapshot = EventLogSnapshot {
                        accepted: st.view().event_log().accepted().to_vec(),
                        rejected: Vec::new(),
                    };
                    let probe_store = if include_context { store } else { ContextStore::new() };
                    let report = InvariantOracle::verify_replay_confluence_with_contexts(
                        &snapshot,
                        &probe_store,
                        seed,
                        trials,
                    );
                    if include_context {
                        prop_assert!(report.is_ok());
                        if let Ok(rep) = report {
                            prop_assert_eq!(rep.seed, SimSeed(seed));
                            prop_assert_eq!(rep.trials_passed, trials);
                            prop_assert_eq!(rep.accepted_events, snapshot.accepted.len());
                            prop_assert!(rep.distinct_linearizations >= 1);
                        }
                    } else {
                        let is_missing = matches!(
                            report,
                            Err(OracleError::ReplayFailed(KernelError::MissingContext(id)))
                                if id == ctx
                        );
                        prop_assert!(is_missing);
                    }
                }
            }
        }
    }

    mod verify_replay_confluence_with_contexts {
        use symbiote_context::ContextStore;
        use symbiote_kernel::KernelError;

        use crate::{OracleError, SimSeed, verify_replay_confluence_with_contexts};

        use super::*;

        proptest! {
            #[test]
            fn executes_requested_trials_with_contexts_and_rejects_missing_store(
                seed in any::<u64>(),
                trials in 1usize..=8,
                include_context in any::<bool>(),
            ) {
                let Ok(workflow) = fan_out_join(
                    CapabilityId::const_new::<1>(),
                    vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                    CapabilityId::const_new::<4>(),
                ) else {
                    return Err(TestCaseError::fail("failed to build fork_join workflow"));
                };
                let mut store = ContextStore::<String>::new();
                let Ok(ctx) = store.intern(symbiote_context::Context::empty()) else {
                    return Err(TestCaseError::fail("failed to intern empty context"));
                };
                let tag = GuardTag::const_new::<1>();
                let mut st = ExecutionState::new();
                let steps = [
                    (1, 1, Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                        run_salt: None,
                    }),
                    (1, 2, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    }),
                    (1, 3, Command::SubmitJob {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                    }),
                    (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
                    (2, 2, Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    }),
                    (1, 4, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<2>(),
                        transition: TransitionId::const_new::<2>(),
                        selected_indices: vec![0],
                    }),
                    (1, 5, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<3>(),
                        transition: TransitionId::const_new::<3>(),
                        selected_indices: vec![0],
                    }),
                ];
                for (p, s, cmd) in steps {
                    let Ok(eid) = EventId::try_new(p, s) else {
                        return Err(TestCaseError::fail("invalid EventId"));
                    };
                    prop_assert!(st.apply_with_contexts(Proposal::new(eid, cmd), &store).is_ok());
                }
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                let probe_store = if include_context { store } else { ContextStore::new() };
                let report =
                    verify_replay_confluence_with_contexts(&snapshot, &probe_store, seed, trials);
                if include_context {
                    prop_assert!(report.is_ok());
                    if let Ok(rep) = report {
                        prop_assert_eq!(rep.seed, SimSeed(seed));
                        prop_assert_eq!(rep.trials_passed, trials);
                        prop_assert_eq!(rep.accepted_events, snapshot.accepted.len());
                        prop_assert!(rep.distinct_linearizations >= 1);
                    }
                } else {
                    let is_missing = matches!(
                        report,
                        Err(OracleError::ReplayFailed(KernelError::MissingContext(id)))
                            if id == ctx
                    );
                    prop_assert!(is_missing);
                }
            }
        }
    }

    mod check_store_parity {
        use std::collections::BTreeSet;

        use symbiote_event_log::{Accepted, EventId};
        use symbiote_kernel::{ExecutionState, Fact};
        use symbiote_runtime::{EventLogSnapshot, EventLogStore, StoreError};

        use super::super::check_store_parity;
        use super::*;

        struct SnapshotStub(EventLogSnapshot);

        impl EventLogStore for SnapshotStub {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                Ok(self.0.clone())
            }

            fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
                Ok(())
            }

            fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
                Ok(())
            }
        }

        proptest! {
            #[test]
            fn passes_iff_rejected_ids_are_unique_and_equal_live_set(
                live_seqs in prop::collection::vec(1u64..=16, 0..=8),
                snap_seqs in prop::collection::vec(1u64..=16, 0..=8),
            ) {
                let mut state = ExecutionState::new();
                let mut live_set = BTreeSet::new();
                for seq in live_seqs {
                    if let Ok(id) = EventId::try_new(2, seq) {
                        let _ = live_set.insert(id);
                        let _ = state.restore_rejected(id);
                    }
                }
                let snap_rejected: Vec<EventId> = snap_seqs
                    .into_iter()
                    .filter_map(|seq| EventId::try_new(2, seq).ok())
                    .collect();
                let snap_set: BTreeSet<EventId> = snap_rejected.iter().copied().collect();
                let no_dups = snap_set.len() == snap_rejected.len();
                let store = SnapshotStub(EventLogSnapshot {
                    accepted: Vec::new(),
                    rejected: snap_rejected,
                });
                prop_assert_eq!(
                    check_store_parity(&state.view(), &store).is_ok(),
                    no_dups && snap_set == live_set
                );
            }
        }
    }

    mod check_ranked_prefix {
        use symbiote_scheduler::{
            CapabilityPriorityRanker, CausalFifoRanker, SchedulerPolicy, SessionDisposition,
            plan_submissions,
        };

        use super::*;
        use crate::oracle::check_ranked_prefix;

        proptest! {
            #[test]
            fn planned_selection_always_passes_check_ranked_prefix_for_any_capacity(
                cap_raw in 1usize..=8,
                use_cap_ranker in any::<bool>(),
            ) {
                let cap = Capacity::try_new(cap_raw).unwrap_or(Capacity::const_new::<1>());
                if let Ok(wf) = fan_out_join(
                    CapabilityId::const_new::<1>(),
                    vec![
                        CapabilityId::const_new::<40>(),
                        CapabilityId::const_new::<10>(),
                        CapabilityId::const_new::<25>(),
                    ],
                    CapabilityId::const_new::<50>(),
                ) {
                    let mut state = ExecutionState::new();
                    if let Ok(e1) = EventId::try_new(1, 1) {
                        drop(state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        )));
                    }
                    if let Some(split) = state.view().ready_atomic_transitions().first().cloned()
                        && let (Ok(e2), Ok(e3), Ok(e4), Ok(e5)) = (
                            EventId::try_new(1, 2),
                            EventId::try_new(1, 3),
                            EventId::try_new(1, 4),
                            EventId::try_new(1, 5),
                        )
                    {
                        drop(state.apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                job: JobId::const_new::<1>(),
                                scope: split.scope,
                                transition: split.transition,
                                selected_indices: split.selected_indices,
                            },
                        )));
                        drop(state.apply(Proposal::new(
                            e3,
                            Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None },
                        )));
                        drop(state.apply(Proposal::new(
                            e4,
                            Command::MarkRunning { job: JobId::const_new::<1>() },
                        )));
                        drop(state.apply(Proposal::new(
                            e5,
                            Command::ReportSuccess {
                                job: JobId::const_new::<1>(),
                                outcome: GuardTag::const_new::<1>(),
                                output_context_id: ContextId::const_new::<2>(),
                                proposed_expansion: None,
                            },
                        )));
                    }
                    let ready = state.view().ready_atomic_transitions();
                    for (idx, item) in ready.into_iter().enumerate() {
                        if let (Ok(eid), Ok(jid)) = (
                            EventId::try_new(1, 10 + idx as u64),
                            JobId::try_new(2 + idx as u64),
                        ) {
                            drop(state.apply(Proposal::new(
                                eid,
                                Command::CreateJob {
                                    job: jid,
                                    scope: item.scope,
                                    transition: item.transition,
                                    selected_indices: item.selected_indices,
                                },
                            )));
                        }
                    }
                    if use_cap_ranker {
                        let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                        if let SessionDisposition::Selected(batch) =
                            plan_submissions(&state.view(), &policy)
                        {
                            prop_assert_eq!(
                                check_ranked_prefix(&state.view(), &policy, &batch),
                                Ok(())
                            );
                        }
                    } else {
                        let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                        if let SessionDisposition::Selected(batch) =
                            plan_submissions(&state.view(), &policy)
                        {
                            prop_assert_eq!(
                                check_ranked_prefix(&state.view(), &policy, &batch),
                                Ok(())
                            );
                        }
                    }
                }
            }
        }
    }
}
