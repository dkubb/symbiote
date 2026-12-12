//! Step-level `InvariantOracle` and randomized causal replay-confluence verifier.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_context::ContextId;
use symbiote_event_log::{Accepted, CausalRecord, EventId};
use symbiote_kernel::{ExecutionState, ExecutionView, Fact, JobId, KernelError, ScopeRollup};
use symbiote_petri::GuardTag;
use symbiote_runtime::EventLogSnapshot;
use symbiote_scheduler::Capacity;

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
        }
    }
}

impl core::error::Error for OracleError {}

/// Replay-invariant observable summary derived from an [`ExecutionView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFingerprint {
    /// Active admitted `Job` count (`Submitted`, `Running`, `InDoubt`, `CancelObserved`).
    pub admission_count: usize,
    /// Whether at least one `Token` reached the root `WorkflowNet`'s `exit` place.
    pub is_root_exited: bool,
    /// Sorted multiset of root `exit` tokens as `(EventId, ContextId, GuardTag)`.
    pub root_exit_tokens: Vec<(EventId, ContextId, GuardTag)>,
    /// Hierarchical [`ScopeRollup`] entries in ascending `ScopeInstanceId` order.
    pub scope_rollup: Vec<ScopeRollup>,
    /// Recorded late-notification `EventId`s per `JobId` as exposed by [`ExecutionView::late_notifications`].
    pub late_notifications: BTreeMap<JobId, Vec<EventId>>,
}

impl StateFingerprint {
    /// Capture the canonical [`StateFingerprint`] from a read-only [`ExecutionView`].
    #[must_use]
    pub fn from_view(view: &ExecutionView<'_>) -> Self {
        let mut root_exit_tokens: Vec<(EventId, ContextId, GuardTag)> = view
            .root_exit_tokens()
            .into_iter()
            .map(|tok| (*tok.origin(), *tok.data(), *tok.tag()))
            .collect();
        root_exit_tokens.sort();
        let mut late_notifications = BTreeMap::new();
        for event in view.event_log().accepted() {
            if let Fact::LateNotificationRecorded { job, .. } = event.payload() {
                drop(late_notifications.insert(*job, view.late_notifications(*job).to_vec()));
            }
        }
        Self {
            admission_count: view.admission_count(),
            is_root_exited: view.is_root_exited(),
            root_exit_tokens,
            scope_rollup: view.scope_rollup(),
            late_notifications,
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
    if expected.late_notifications != actual.late_notifications {
        return Err(OracleError::StateMismatch { field: "late_notifications" });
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
    use symbiote_atlas::{composite_step, fan_out_join, sequence};
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, FailureKind, INITIAL_REVISION_ID, JobId,
        KernelError, ROOT_SCOPE_ID, RetrySafetyEvidence, RevisionId, ScopeDrainState,
        ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::EventLogSnapshot;
    use symbiote_scheduler::Capacity;

    use super::{
        InvariantOracle, OracleError, StateFingerprint, check_disjoint_event_ids,
        check_fingerprint_match, check_step_invariants, verify_replay_confluence,
    };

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
                    },
                ),
                (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                (1, 3, Command::SubmitJob { job: j1 }),
                (2, 1, Command::MarkRunning { job: j1 }),
                (2, 2, succeed_cmd(j1, ctx, tag, None)),
                (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                (1, 6, Command::SubmitJob { job: j2 }),
                (1, 7, Command::SubmitJob { job: j3 }),
                (1, 8, Command::RequestCancel { job: j3 }),
                (2, 3, Command::MarkRunning { job: j2 }),
                (2, 4, Command::MarkRunning { job: j3 }),
                (1, 9, Command::RequestCancel { job: j2 }),
                (2, 5, succeed_cmd(j2, ctx, tag, None)),
                (2, 6, succeed_cmd(j3, ctx, tag, None)),
                (1, 10, create_cmd(ROOT_SCOPE_ID, j4, TransitionId::const_new::<4>(), vec![0, 0])),
                (1, 11, Command::SubmitJob { job: j4 }),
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
                    entry_outcome: tag,
                },
            ),
            (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
            (1, 4, Command::SubmitJob { job: j1 }),
            (2, 1, Command::MarkInDoubt { job: j1 }),
            (2, 2, evid_cmd(j1, RetrySafetyEvidence::typed_semantics(1))),
            (1, 5, Command::RetryJob { superseded: j1, replacement: j2, evidence_event: evid_id }),
            (1, 6, Command::SubmitJob { job: j2 }),
            (2, 3, Command::MarkRunning { job: j2 }),
            (2, 4, succeed_cmd(j2, ctx, tag, Some(e1))),
            (1, 7, splice_cmd(c_scope, succ_j2, RevisionId::const_new::<2>())),
            (1, 8, create_cmd(c_scope, j3, TransitionId::const_new::<2>(), vec![0])),
            (1, 9, Command::SubmitJob { job: j3 }),
            (2, 5, Command::MarkInDoubt { job: j3 }),
            (2, 6, evid_cmd(j3, RetrySafetyEvidence::explicit_policy(9))),
            (2, 7, Command::ReconcileRunning { job: j3 }),
            (2, 8, succeed_cmd(j3, ctx, tag, Some(e2))),
            (1, 10, splice_cmd(c_scope, succ_j3, RevisionId::const_new::<3>())),
            (1, 11, create_cmd(c_scope, j4, TransitionId::const_new::<3>(), vec![0])),
            (1, 12, Command::SubmitJob { job: j4 }),
            (2, 9, Command::MarkInDoubt { job: j4 }),
            (2, 10, evid_cmd(j4, RetrySafetyEvidence::explicit_policy(10))),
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
        use super::*;

        #[test]
        fn detects_mismatch_on_every_observable_field() {
            let checked = EventId::try_new(1, 1).ok().map(|eid| {
                let base = StateFingerprint {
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
                    late_notifications: std::collections::BTreeMap::new(),
                };
                assert_eq!(check_fingerprint_match(&base, &base), Ok(()));

                let mut diff_adm = base.clone();
                diff_adm.admission_count = 2;
                assert_eq!(
                    check_fingerprint_match(&base, &diff_adm),
                    Err(OracleError::StateMismatch { field: "admission_count" })
                );

                let mut diff_exited = base.clone();
                diff_exited.is_root_exited = true;
                assert_eq!(
                    check_fingerprint_match(&base, &diff_exited),
                    Err(OracleError::StateMismatch { field: "is_root_exited" })
                );

                let mut diff_tokens = base.clone();
                diff_tokens.root_exit_tokens.push((
                    eid,
                    ContextId::const_new::<1>(),
                    GuardTag::const_new::<1>(),
                ));
                assert_eq!(
                    check_fingerprint_match(&base, &diff_tokens),
                    Err(OracleError::StateMismatch { field: "root_exit_tokens" })
                );

                let mut diff_rollup = base.clone();
                diff_rollup.scope_rollup.clear();
                assert_eq!(
                    check_fingerprint_match(&base, &diff_rollup),
                    Err(OracleError::StateMismatch { field: "scope_rollup" })
                );

                let mut diff_late = base.clone();
                drop(diff_late.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                assert_eq!(
                    check_fingerprint_match(&base, &diff_late),
                    Err(OracleError::StateMismatch { field: "late_notifications" })
                );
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
                    (1, 3, Command::SubmitJob { job: j1 }),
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
                    (1, 6, Command::SubmitJob { job: j2 }),
                    (1, 7, Command::SubmitJob { job: j3 }),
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
                                entry_outcome: tag,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1 }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, Command::SubmitJob { job: j2 }),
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
                                entry_outcome: tag,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1 }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, Command::SubmitJob { job: j2 }),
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
                                entry_outcome: tag,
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
                                entry_outcome: tag,
                            },
                        ),
                        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                        (1, 4, Command::SubmitJob { job: j1 }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                        (1, 6, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                        (1, 7, Command::SubmitJob { job: j3 }),
                        (2, 3, Command::MarkRunning { job: j3 }),
                        (2, 4, succeed_cmd(j3, ctx, tag, Some(exp))),
                        (1, 8, splice_cmd(c_scope, succ_j3, RevisionId::const_new::<2>())),
                        (1, 9, Command::SubmitJob { job: j2 }),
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
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1 }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (
                            3,
                            1,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (1, 4, Command::SubmitJob { job: j2 }),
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
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1 }),
                        (2, 1, Command::MarkRunning { job: j1 }),
                        (2, 2, succeed_cmd(j1, ctx, tag, None)),
                        (
                            3,
                            1,
                            create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0]),
                        ),
                        (1, 4, Command::SubmitJob { job: j2 }),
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
                                entry_outcome: tag,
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
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1 }),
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
            let exp_a = sequence(vec![CapabilityId::const_new::<10>(); 130]).ok();
            let exp_b = sequence(vec![CapabilityId::const_new::<11>(); 130]).ok();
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
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1 }),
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
                        (1, 6, Command::SubmitJob { job: j2 }),
                        (1, 7, Command::SubmitJob { job: j3 }),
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
            let oversized_1 = sequence(vec![CapabilityId::const_new::<10>(); 255]).ok();
            let oversized_2 = sequence(vec![CapabilityId::const_new::<11>(); 255]).ok();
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
                            },
                        ),
                        (
                            1,
                            2,
                            create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0]),
                        ),
                        (1, 3, Command::SubmitJob { job: j1 }),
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
                        (1, 7, Command::SubmitJob { job: j2 }),
                        (1, 8, Command::SubmitJob { job: j3 }),
                        (1, 9, Command::SubmitJob { job: j4 }),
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

        use super::*;

        proptest! {
            #[test]
            fn matches_equality_on_admission_and_exit_flags(
                a_adm in 0usize..=8,
                b_adm in 0usize..=8,
                a_exit in any::<bool>(),
                b_exit in any::<bool>(),
                a_late in any::<bool>(),
                b_late in any::<bool>(),
            ) {
                let mut lhs_late = BTreeMap::new();
                let mut rhs_late = BTreeMap::new();
                if let Ok(eid) = EventId::try_new(1, 1) {
                    if a_late {
                        drop(lhs_late.insert(JobId::const_new::<1>(), vec![eid]));
                    }
                    if b_late {
                        drop(rhs_late.insert(JobId::const_new::<1>(), vec![eid]));
                    }
                }
                let lhs = StateFingerprint {
                    admission_count: a_adm,
                    is_root_exited: a_exit,
                    root_exit_tokens: Vec::new(),
                    scope_rollup: Vec::new(),
                    late_notifications: lhs_late,
                };
                let rhs = StateFingerprint {
                    admission_count: b_adm,
                    is_root_exited: b_exit,
                    root_exit_tokens: Vec::new(),
                    scope_rollup: Vec::new(),
                    late_notifications: rhs_late,
                };
                prop_assert_eq!(check_fingerprint_match(&lhs, &rhs).is_ok(), lhs == rhs);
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
                            entry_outcome: tag,
                        }),
                        (1, 2, Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        }),
                        (1, 3, Command::SubmitJob { job: JobId::const_new::<1>() }),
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
}
