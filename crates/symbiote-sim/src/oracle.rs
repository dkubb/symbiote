//! Step-level `InvariantOracle` and randomized causal replay-confluence verifier.

use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::{PatternId, PatternVersion};
use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{Accepted, CausalDepth, CausalRecord, EventId};
use symbiote_kernel::{
    ArtifactDigest, CapabilityId, CoordinatorSteeringState, CreatedJobSummary, ExecutionState,
    ExecutionView, Fact, FailureKind, INITIAL_REVISION_ID, JobId, JobPhase, JobRecord, KernelError,
    KernelToken, LateNotificationCount, ReadyTransition, RetryEvidenceCount, RetrySafetyEvidence,
    RevisionId, ScopeInstanceId, ScopeRollup, SessionId, SessionLateNotificationCount,
    SessionRecord, SessionRunSalt, SessionStatus, SpliceAdmissibility, SteeringGuidance,
    UnmatchedDataToken, should_advance_session_head,
};
use symbiote_petri::{GuardTag, Marking, WorkflowNet};
use symbiote_runtime::{
    AcceptedReportMetadata, ArtifactLookup, ArtifactStore, EventLogSnapshot, EventLogStore,
    ExpansionProposalIdentity, JobReportCursor, JobReportSeq, ProducerDescriptor,
    ProducerDescriptorLookup, StoreError, WORKER_PRODUCER, WorkerJobOwnership, WorkerPort,
    WorkerRetentionState,
};
use symbiote_scheduler::{Capacity, Ranker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::rng::{SimRng, SimSeed};

/// Typed invariant violation returned by [`InvariantOracle`] checks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OracleError {
    /// Admitted `Job` count exceeded configured scheduler [`Capacity`].
    #[error("admitted job count {admitted} exceeded capacity {}", .capacity.as_usize())]
    CapacityExceeded {
        /// Observed admitted `Job` count.
        admitted: usize,
        /// Configured scheduler [`Capacity`].
        capacity: Capacity,
    },
    /// An [`EventId`] appeared in both accepted and rejected sets.
    #[error("event id {0} appears in both accepted and rejected sets")]
    AcceptedRejectedOverlap(EventId),
    /// Replaying accepted `Fact`s through [`ExecutionState::replay`] failed.
    #[error("replay verification failed: {0}")]
    ReplayFailed(KernelError),
    /// Two derived [`StateFingerprint`] snapshots disagreed on a confluence field.
    #[error("state fingerprint mismatch on field `{field}`")]
    StateMismatch {
        /// Name of the first differing observable field.
        field: &'static str,
    },
    /// A step with a real child process did not give the expected result.
    #[error("real process step `{step}` failed: {detail}")]
    ProcessStepFailed {
        /// Name of the step.
        step: &'static str,
        /// What the step saw, cut to a fixed length.
        detail: String,
    },
    /// Loading an [`EventLogSnapshot`] from [`EventLogStore`] failed.
    #[error("event log store snapshot load failed: {0}")]
    StoreLoadFailed(StoreError),
    /// Persisted [`EventLogSnapshot`] diverged from the live [`ExecutionView`] event log.
    #[error("event log store snapshot diverged from live state on `{detail}`")]
    StoreSnapshotMismatch {
        /// Description of the differing store-parity surface (`accepted`, `rejected`,
        /// `rejected_duplicates`, `accepted_report_metadata`, or `job_report_cursors`).
        detail: &'static str,
    },
    /// Submitted `JobId` batch violated the independent ranked-prefix admission contract.
    #[error("submitted batch {submitted:?} violated ranked-prefix admission contract")]
    RankedPrefixViolation {
        /// Submitted `JobId` batch that failed ranked-prefix verification.
        submitted: Vec<JobId>,
    },
    /// Persisted `producer_descriptor_id` on `Fact::JobSubmitted` diverged from `JobRecord`
    /// or failed content-addressed resolution/integrity verification in [`ArtifactStore`].
    #[error("producer provenance mismatch for job {job}: {detail}")]
    ProducerProvenanceMismatch {
        /// `JobId` whose producer provenance check failed.
        job: JobId,
        /// Human-readable diagnostic describing the provenance mismatch.
        detail: String,
    },
    /// A configured secret value leaked into an output or diagnostic string.
    #[error("secret value echoed in output index {output_index}")]
    SecretEchoDetected {
        /// Zero-based index of the output string containing the leaked secret.
        output_index: usize,
    },
    /// Observed subprocess working directory disagreed with the configured contract.
    #[error("working directory mismatch: expected {expected:?}, observed {observed:?}")]
    WorkingDirMismatch {
        /// Expected working directory, if any.
        expected: Option<String>,
        /// Observed working directory, if any.
        observed: Option<String>,
    },
    /// Worker port ownership or retention disagreed with completed `Job` state.
    #[error("worker ownership violation for job {job}: {detail}")]
    WorkerOwnershipViolation {
        /// `JobId` whose worker ownership check failed, or `JobId(1)` for port-wide retention.
        job: JobId,
        /// Short machine-readable detail naming the violated ownership invariant.
        detail: &'static str,
    },
    /// A non-terminal `Job` remained stranded when the `Session` completed.
    #[error("stranded non-terminal job {job} detected in phase {phase:?}")]
    StrandedJobDetected {
        /// Stranded `JobId`.
        job: JobId,
        /// Observed non-terminal [`JobPhase`].
        phase: JobPhase,
    },
    /// Chaos sweep failed to exercise the required minimum count for a fault class.
    #[error("fault class `{fault_class}` fired {observed} times (minimum required: {minimum})")]
    InsufficientFaultsFired {
        /// Name of the under-exercised fault class.
        fault_class: &'static str,
        /// Observed count fired during the sweep.
        observed: usize,
        /// Required minimum count.
        minimum: usize,
    },
}

/// Raw `(RevisionId, WorkflowNet)` entries captured from [`ExecutionView::scope_continuations`].
pub type ScopeContinuationWorkflows = Vec<(RevisionId, WorkflowNet<CapabilityId, GuardTag>)>;

/// Raw `(RevisionId, Marking)` entries captured from [`ExecutionView::scope_continuation_marking`].
pub type ScopeContinuationMarkings = Vec<(RevisionId, Marking<KernelToken>)>;

/// Exhaustive arrival-order-invariant projection derived from an [`ExecutionView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFingerprint {
    /// Active [`SessionId`] (first started), or `None` before `StartSession`.
    pub session_id: Option<SessionId>,
    /// All materialized [`SessionRecord`]s in ascending `SessionId` order.
    pub sessions: BTreeMap<SessionId, SessionRecord>,
    /// Total reverse lookup from every registered `ContextId` to its owning `SessionId`.
    pub context_owners: BTreeMap<ContextId, SessionId>,
    /// Persisted [`SessionRunSalt`] from the first `StartSession`, if any.
    pub run_salt: Option<SessionRunSalt>,
    /// Highest [`RevisionId`] assigned across all scopes in this `Session`.
    pub highest_revision: RevisionId,
    /// Bounded session-wide count of recorded late notifications.
    pub session_late_notification_count: SessionLateNotificationCount,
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
    /// across the `Job`'s history.
    pub retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
    /// Recorded retry-safety evidence for each `Job`'s current `InDoubt` episode,
    /// governing which `EventId`s authorize a live `Command::RetryJob`.
    pub current_retry_evidence: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
    /// Active durable [`CoordinatorSteeringState`] reconstructed from steering facts.
    pub steering_state: CoordinatorSteeringState,
    /// Ordered FIFO queue of unconsumed global [`SteeringGuidance`] entries awaiting submission.
    pub pending_guidance: Vec<SteeringGuidance>,
    /// Ordered FIFO queue of unconsumed per-`Session` [`SteeringGuidance`] entries.
    pub session_pending_guidance: BTreeMap<SessionId, Vec<SteeringGuidance>>,
    /// Ordered FIFO [`SteeringGuidance`] entries durably consumed per submitted `JobId`.
    pub job_consumed_guidance: BTreeMap<JobId, Vec<SteeringGuidance>>,
}

impl StateFingerprint {
    /// Capture the exhaustive canonical [`StateFingerprint`] from a read-only [`ExecutionView`].
    #[must_use]
    pub fn from_view(view: &ExecutionView<'_>) -> Self {
        let scope_rollup = view.scope_rollup();
        let scope_maps = collect_scope_fingerprint_maps(*view, &scope_rollup);
        let pending_expansions = view
            .pending_expansions()
            .into_iter()
            .map(|(scope, event_id)| {
                (scope, event_id, view.pending_splice_admissibility(scope, event_id))
            })
            .collect();
        let job_maps = collect_job_fingerprint_maps(*view);
        let current_retry_evidence =
            collect_current_retry_evidence(*view, job_maps.jobs.keys().copied());
        let job_consumed_guidance =
            collect_job_consumed_guidance(*view, job_maps.jobs.keys().copied());
        let sessions: BTreeMap<SessionId, SessionRecord> =
            view.sessions().into_iter().map(|rec| (rec.session_id, rec.clone())).collect();
        let context_owners = view.context_owners().clone();
        let mut session_pending_guidance = BTreeMap::new();
        for &sid in sessions.keys() {
            let queued = view.session_pending_guidance(sid);
            if !queued.is_empty() {
                drop(session_pending_guidance.insert(sid, queued.to_vec()));
            }
        }
        Self {
            session_id: view.session_id(),
            sessions,
            context_owners,
            run_salt: view.run_salt(),
            highest_revision: view.highest_revision(),
            session_late_notification_count: view.session_late_notification_count(),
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
            scope_markings: scope_maps.markings,
            scope_workflows: scope_maps.workflows,
            scope_continuations: scope_maps.continuations,
            scope_continuation_markings: scope_maps.continuation_markings,
            jobs: job_maps.jobs,
            late_notifications: job_maps.late_notifications,
            retry_evidence_events: job_maps.retry_evidence_events,
            current_retry_evidence,
            steering_state: view.steering_state(),
            pending_guidance: view.pending_guidance().to_vec(),
            session_pending_guidance,
            job_consumed_guidance,
        }
    }
}

type ContinuationWorkflowList = Vec<(RevisionId, WorkflowNet<CapabilityId, GuardTag>)>;
type ContinuationMarkingList = Vec<(RevisionId, Marking<KernelToken>)>;

struct ScopeFingerprintMaps {
    markings: BTreeMap<ScopeInstanceId, Marking<KernelToken>>,
    workflows: BTreeMap<ScopeInstanceId, WorkflowNet<CapabilityId, GuardTag>>,
    continuations: BTreeMap<ScopeInstanceId, ContinuationWorkflowList>,
    continuation_markings: BTreeMap<ScopeInstanceId, ContinuationMarkingList>,
}

struct JobFingerprintMaps {
    jobs: BTreeMap<JobId, JobRecord>,
    late_notifications: BTreeMap<JobId, Vec<EventId>>,
    retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
}

fn collect_scope_fingerprint_maps(
    view: ExecutionView<'_>,
    scope_rollup: &[ScopeRollup],
) -> ScopeFingerprintMaps {
    let mut scope_markings = BTreeMap::new();
    let mut scope_workflows = BTreeMap::new();
    let mut scope_continuations = BTreeMap::new();
    let mut scope_continuation_markings = BTreeMap::new();
    for rollup in scope_rollup {
        scope_markings
            .extend(view.scope_marking(rollup.scope_id).cloned().map(|m| (rollup.scope_id, m)));
        scope_workflows
            .extend(view.scope_workflow(rollup.scope_id).cloned().map(|w| (rollup.scope_id, w)));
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
    ScopeFingerprintMaps {
        markings: scope_markings,
        workflows: scope_workflows,
        continuations: scope_continuations,
        continuation_markings: scope_continuation_markings,
    }
}

fn collect_job_fingerprint_maps(view: ExecutionView<'_>) -> JobFingerprintMaps {
    let mut jobs = BTreeMap::new();
    let mut late_notifications = BTreeMap::new();
    let mut retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>> =
        BTreeMap::new();
    for event in view.event_log().accepted() {
        match event.payload() {
            Fact::JobCreated { job, .. } | Fact::JobRetried { replacement: job, .. } => {
                jobs.extend(view.job(*job).cloned().map(|record| (*job, record)));
            }
            Fact::LateNotificationRecorded { job, .. } => {
                drop(late_notifications.insert(*job, view.late_notifications(*job).to_vec()));
            }
            Fact::RetryEvidenceRecorded { job, .. } => {
                retry_evidence_events.entry(*job).or_default().extend(
                    view.retry_evidence(*job, event.id())
                        .copied()
                        .map(|evidence| (event.id(), evidence)),
                );
            }
            Fact::SessionStarted { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. } => {}
        }
    }
    JobFingerprintMaps { jobs, late_notifications, retry_evidence_events }
}

fn collect_current_retry_evidence(
    view: ExecutionView<'_>,
    jobs: impl Iterator<Item = JobId>,
) -> BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>> {
    let mut out = BTreeMap::new();
    for job_id in jobs {
        let entries: BTreeMap<EventId, RetrySafetyEvidence> = view
            .current_retry_evidence(job_id)
            .iter()
            .filter_map(|&event_id| {
                view.retry_evidence(job_id, event_id).copied().map(|ev| (event_id, ev))
            })
            .collect();
        if !entries.is_empty() {
            drop(out.insert(job_id, entries));
        }
    }
    out
}

fn collect_job_consumed_guidance(
    view: ExecutionView<'_>,
    jobs: impl Iterator<Item = JobId>,
) -> BTreeMap<JobId, Vec<SteeringGuidance>> {
    let mut out = BTreeMap::new();
    for job_id in jobs {
        let consumed = view.job_consumed_guidance(job_id);
        if !consumed.is_empty() {
            drop(out.insert(job_id, consumed.to_vec()));
        }
    }
    out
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

    /// Verify that `submitted_batch` obeys the ranked-prefix admission contract
    /// against `pre_view` and `policy` using an independent reference ordering
    /// over `(ranker.rank(job), job.causal_depth, job.job_id)` tuples.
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
    /// the submitted `JobId` obeyed the independent ranked-prefix admission contract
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

    /// Independently verify every `Fact::JobSubmitted.producer_descriptor_id` in `view`
    /// matches its derived `JobRecord` and resolves cleanly with intact content digest
    /// from `artifacts`, returning the count of resolved descriptors.
    ///
    /// # Errors
    ///
    /// Returns [`OracleError::ProducerProvenanceMismatch`] if any job record disagrees
    /// with its `Fact::JobSubmitted` digest or if the referenced artifact is missing,
    /// corrupted, unsupported, or fails canonical digest parity.
    pub fn verify_producer_provenance<A: ArtifactStore>(
        view: &ExecutionView<'_>,
        artifacts: &A,
    ) -> Result<usize, OracleError> {
        verify_producer_provenance(view, artifacts)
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
    if expected.sessions != actual.sessions {
        return Err(OracleError::StateMismatch { field: "sessions" });
    }
    if expected.context_owners != actual.context_owners {
        return Err(OracleError::StateMismatch { field: "context_owners" });
    }
    if expected.run_salt != actual.run_salt {
        return Err(OracleError::StateMismatch { field: "run_salt" });
    }
    if expected.highest_revision != actual.highest_revision {
        return Err(OracleError::StateMismatch { field: "highest_revision" });
    }
    if expected.session_late_notification_count != actual.session_late_notification_count {
        return Err(OracleError::StateMismatch { field: "session_late_notification_count" });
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
    if expected.current_retry_evidence != actual.current_retry_evidence {
        return Err(OracleError::StateMismatch { field: "current_retry_evidence" });
    }
    if expected.steering_state != actual.steering_state {
        return Err(OracleError::StateMismatch { field: "steering_state" });
    }
    if expected.pending_guidance != actual.pending_guidance {
        return Err(OracleError::StateMismatch { field: "pending_guidance" });
    }
    if expected.session_pending_guidance != actual.session_pending_guidance {
        return Err(OracleError::StateMismatch { field: "session_pending_guidance" });
    }
    if expected.job_consumed_guidance != actual.job_consumed_guidance {
        return Err(OracleError::StateMismatch { field: "job_consumed_guidance" });
    }
    Ok(())
}

fn check_cancel_lineage_facts<'a>(
    facts: impl IntoIterator<Item = &'a Fact>,
) -> Result<(), OracleError> {
    check_cancel_lineage_facts_iter(&mut facts.into_iter())
}

fn check_cancel_lineage_facts_iter(
    facts: &mut dyn Iterator<Item = &Fact>,
) -> Result<(), OracleError> {
    let mut cancel_requested = BTreeSet::new();
    let mut cancel_acknowledged = BTreeSet::new();
    for fact in facts {
        match fact {
            Fact::CancelRequested { job, .. } => {
                let _ = cancel_requested.insert(*job);
            }
            Fact::CancelAcknowledged { job, .. } => {
                let _ = cancel_acknowledged.insert(*job);
            }
            Fact::JobRetried { superseded, .. } if cancel_requested.contains(superseded) => {
                return Err(OracleError::StateMismatch { field: "cancel_lineage_retry" });
            }
            Fact::JobSucceeded { job, .. } if cancel_acknowledged.contains(job) => {
                return Err(OracleError::StateMismatch {
                    field: "cancel_lineage_observed_success",
                });
            }
            Fact::SessionStarted { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. }
            | Fact::JobCreated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. } => {}
        }
    }
    Ok(())
}

/// Check that no `Fact::JobRetried` supersedes a `Job` with an active
/// `Fact::CancelRequested` and no `Fact::JobSucceeded` follows a
/// `Fact::CancelAcknowledged` for the same `Job`.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] with field `cancel_lineage_retry` or
/// `cancel_lineage_observed_success`.
pub fn check_cancel_lineage(view: ExecutionView<'_>) -> Result<(), OracleError> {
    check_cancel_lineage_facts(view.event_log().accepted().iter().map(Accepted::payload))
}

fn check_splice_isolation_facts<'a>(
    facts: impl IntoIterator<Item = &'a Fact>,
) -> Result<(), OracleError> {
    check_splice_isolation_facts_iter(&mut facts.into_iter())
}

fn check_splice_isolation_facts_iter(
    facts: &mut dyn Iterator<Item = &Fact>,
) -> Result<(), OracleError> {
    let mut assigned_revisions = BTreeSet::new();
    let _ = assigned_revisions.insert(INITIAL_REVISION_ID);
    for fact in facts {
        match fact {
            Fact::SpliceAdmitted { new_revision, .. } => {
                if !assigned_revisions.insert(*new_revision) {
                    return Err(OracleError::StateMismatch { field: "splice_revision_collision" });
                }
            }
            Fact::SessionStarted { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. }
            | Fact::JobCreated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. } => {}
        }
    }
    Ok(())
}

/// Verify splice revision uniqueness across all `Fact::SpliceAdmitted` entries in `view`.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] with field `splice_revision_collision`.
pub fn check_splice_isolation(view: ExecutionView<'_>) -> Result<(), OracleError> {
    check_splice_isolation_facts(view.event_log().accepted().iter().map(Accepted::payload))
}

const fn is_terminal_job_phase(phase: JobPhase) -> bool {
    match phase {
        JobPhase::Succeeded | JobPhase::Failed | JobPhase::Cancelled | JobPhase::Retried => true,
        JobPhase::Created
        | JobPhase::Submitted
        | JobPhase::Running
        | JobPhase::InDoubt
        | JobPhase::CancelObserved => false,
    }
}

fn collect_materialized_job_ids(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut job_ids = BTreeSet::new();
    for event in view.event_log().accepted() {
        match event.payload() {
            Fact::JobCreated { job, .. } | Fact::JobRetried { replacement: job, .. } => {
                let _ = job_ids.insert(*job);
            }
            Fact::SessionStarted { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. } => {}
        }
    }
    job_ids
}

/// Verify that every materialized `Job` in a completed `Session` has reached a
/// terminal [`JobPhase`] (`Succeeded`, `Failed`, `Cancelled`, or `Retried`) with
/// zero stranded `InDoubt`, `CancelObserved`, or active `Job`s.
///
/// # Errors
///
/// Returns [`OracleError::StrandedJobDetected`] on the first non-terminal `Job`.
pub fn check_no_stranded_jobs(view: ExecutionView<'_>) -> Result<(), OracleError> {
    for job in collect_materialized_job_ids(view) {
        if let Some(phase) =
            view.job(job).map(JobRecord::phase).filter(|&p| !is_terminal_job_phase(p))
        {
            return Err(OracleError::StrandedJobDetected { job, phase });
        }
    }
    Ok(())
}

fn check_worker_ownership_on_completion_dyn(
    view: ExecutionView<'_>,
    ownership_of: &dyn Fn(JobId) -> WorkerJobOwnership,
) -> Result<(), OracleError> {
    for job in collect_materialized_job_ids(view) {
        if view.job(job).is_some_and(|rec| {
            crate::store::all_true(&[
                is_terminal_job_phase(rec.phase()),
                ownership_of(job) == WorkerJobOwnership::Owned,
            ])
        }) {
            return Err(OracleError::WorkerOwnershipViolation {
                job,
                detail: "terminal_job_still_owned",
            });
        }
    }
    Ok(())
}

/// Verify that `worker` no longer claims [`WorkerJobOwnership::Owned`] for any
/// terminal `Job` recorded in `view`.
///
/// # Errors
///
/// Returns [`OracleError::WorkerOwnershipViolation`] if any terminal `Job` is
/// still reported as owned by `worker`.
pub fn check_worker_ownership_on_completion<Item, W: WorkerPort<Item>>(
    worker: &W,
    view: ExecutionView<'_>,
) -> Result<(), OracleError> {
    check_worker_ownership_on_completion_dyn(view, &|job| worker.job_ownership(job))
}

fn check_worker_clean_on_completion_dyn(
    view: ExecutionView<'_>,
    retention: WorkerRetentionState,
    ownership_of: &dyn Fn(JobId) -> WorkerJobOwnership,
) -> Result<(), OracleError> {
    check_worker_ownership_on_completion_dyn(view, ownership_of).and_then(|()| match retention {
        WorkerRetentionState::Clean => Ok(()),
        WorkerRetentionState::RetainingWork => Err(OracleError::WorkerOwnershipViolation {
            job: JobId::const_new::<1>(),
            detail: "worker_still_retaining_work",
        }),
    })
}

/// Verify both [`check_worker_ownership_on_completion`] and that `worker` reports
/// [`WorkerRetentionState::Clean`] after all `Job`s drain.
///
/// # Errors
///
/// Returns [`OracleError::WorkerOwnershipViolation`] if any terminal `Job` is
/// still owned or if `worker` still retains work.
pub fn check_worker_clean_on_completion<Item, W: WorkerPort<Item>>(
    worker: &W,
    view: ExecutionView<'_>,
) -> Result<(), OracleError> {
    check_worker_clean_on_completion_dyn(view, worker.retention_state(), &|job| {
        worker.job_ownership(job)
    })
}

/// Verify that no non-empty secret in `secrets` appears in any rendered output
/// or diagnostic string in `outputs`.
///
/// # Errors
///
/// Returns [`OracleError::SecretEchoDetected`] naming the first offending output index.
pub fn check_no_secret_echo(outputs: &[&str], secrets: &[&str]) -> Result<(), OracleError> {
    for (idx, output) in outputs.iter().enumerate() {
        for &secret in secrets {
            if !secret.is_empty() && output.contains(secret) {
                return Err(OracleError::SecretEchoDetected { output_index: idx });
            }
        }
    }
    Ok(())
}

/// Verify that neither a full secret nor any contiguous fragment of length
/// `min_fragment_len` characters from any non-empty secret in `secrets` appears
/// in `outputs`.
///
/// Catches partial-secret redaction leaks (such as truncated prefixes, suffixes,
/// or off-by-one slices) that full-canary substring checks miss.
///
/// # Errors
///
/// Returns [`OracleError::SecretEchoDetected`] naming the first offending output index.
pub fn check_no_partial_secret_echo(
    outputs: &[&str],
    secrets: &[&str],
    min_fragment_len: usize,
) -> Result<(), OracleError> {
    check_no_secret_echo(outputs, secrets)?;
    if min_fragment_len == 0 {
        return Ok(());
    }
    for &secret in secrets {
        let chars: Vec<char> = secret.chars().collect();
        if chars.len() < min_fragment_len {
            continue;
        }
        for window in chars.windows(min_fragment_len) {
            let fragment: String = window.iter().collect();
            for (idx, output) in outputs.iter().enumerate() {
                if output.contains(fragment.as_str()) {
                    return Err(OracleError::SecretEchoDetected { output_index: idx });
                }
            }
        }
    }
    Ok(())
}

/// Verify that a redacted value's `Display` and `Debug` representations match
/// their exact documented redaction templates so no partial secret bytes can
/// appear anywhere in either output.
///
/// # Errors
///
/// Returns [`OracleError::SecretEchoDetected`] with `output_index: 0` on
/// `Display` mismatch or `output_index: 1` on `Debug` mismatch.
pub fn check_exact_redacted_format(
    display_text: &str,
    debug_text: &str,
    expected_display: &str,
    expected_debug: &str,
) -> Result<(), OracleError> {
    if display_text != expected_display {
        return Err(OracleError::SecretEchoDetected { output_index: 0 });
    }
    if debug_text != expected_debug {
        return Err(OracleError::SecretEchoDetected { output_index: 1 });
    }
    Ok(())
}

/// Opaque proof token proving [`simulate_crash`] terminated a simulated process.
///
/// Only [`simulate_crash`] can construct this type, so
/// [`run_until_simulated_crash`] distinguishes intentional crash injection from
/// real product panics by type rather than fragile panic-message substrings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimulatedCrash(());

/// Terminate the current simulated process immediately by unwinding with
/// [`SimulatedCrash`].
pub fn simulate_crash() -> ! {
    std::panic::resume_unwind(Box::new(SimulatedCrash(())))
}

fn downcast_simulated_crash(payload: Box<dyn core::any::Any + Send>) -> SimulatedCrash {
    match payload.downcast::<SimulatedCrash>() {
        Ok(crashed) => *crashed,
        Err(other) => std::panic::resume_unwind(other),
    }
}

/// Execute `process` until it returns normally or terminates via
/// [`simulate_crash`].
///
/// Any other panic payload is a real defect and is re-unwound untouched instead
/// of being misclassified as a simulated crash.
///
/// # Errors
///
/// Returns [`SimulatedCrash`] only when [`simulate_crash`] unwound out of `process`.
pub fn run_until_simulated_crash<T>(process: impl FnOnce() -> T) -> Result<T, SimulatedCrash> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(process))
        .map_err(downcast_simulated_crash)
}

/// Render any panic payload to a diagnostic string, including non-string payloads.
#[must_use]
pub fn panic_payload_text(payload: &(dyn core::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Return `true` only when `err` represents a genuine full-disk (`ENOSPC` /
/// [`symbiote_runtime::StoreIoErrorKind::StorageFull`]) persistence refusal.
#[inline]
#[must_use]
pub const fn is_enospc_store_error(err: &symbiote_runtime::StoreError) -> bool {
    matches!(
        err,
        symbiote_runtime::StoreError::Io {
            kind: symbiote_runtime::StoreIoErrorKind::StorageFull,
            ..
        }
    )
}

/// Observed results of a full-disk (`ENOSPC`) persistence probe verified by
/// [`verify_enospc_probe_outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnospcProbeOutcome {
    /// Result returned by the write attempted while the volume was full.
    pub full_disk_write: Result<(), symbiote_runtime::StoreError>,
    /// Whether directory entries matched pre-write state (zero leaked temp files).
    pub no_leftover_files: bool,
    /// Whether retrying the write after freeing space succeeded cleanly.
    pub retry_after_free_ok: bool,
    /// Whether reopening the store from disk recovered the exact expected records.
    pub reopen_parity_ok: bool,
}

/// Verify that a full-disk (`ENOSPC`) probe genuinely failed with
/// [`symbiote_runtime::StoreIoErrorKind::StorageFull`], left no temporary
/// files behind, succeeded on retry once space returned, and matched on fresh
/// reopen.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] naming the exact violated check.
pub const fn verify_enospc_probe_outcome(outcome: EnospcProbeOutcome) -> Result<(), OracleError> {
    match outcome.full_disk_write {
        Ok(()) => Err(OracleError::StateMismatch { field: "enospc_write_succeeded_on_full_disk" }),
        Err(err) if !is_enospc_store_error(&err) => {
            Err(OracleError::StateMismatch { field: "enospc_failed_for_non_storage_full_reason" })
        }
        Err(_) if !outcome.no_leftover_files => {
            Err(OracleError::StateMismatch { field: "enospc_leftover_files_after_failure" })
        }
        Err(_) if !outcome.retry_after_free_ok => {
            Err(OracleError::StateMismatch { field: "enospc_retry_after_free_failed" })
        }
        Err(_) if !outcome.reopen_parity_ok => {
            Err(OracleError::StateMismatch { field: "enospc_reopen_parity_mismatch" })
        }
        Err(_) => Ok(()),
    }
}

/// Closed result of probing whether any member of a Unix process group is alive.
///
/// Shell or probe invocation errors are returned as `Err` rather than coerced
/// into [`Self::Dead`], preventing broken probes from passing vacuously.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessGroupProbeStatus {
    /// At least one member of the process group is still alive (`kill -0` exited 0).
    Alive,
    /// No member of the process group exists (`kill -0` exited 1).
    Dead,
}

/// Classify the exit code of a POSIX `kill -0 -<pgid>` liveness probe.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] when `exit_code` is neither `Some(0)`
/// nor `Some(1)`.
pub const fn classify_process_group_probe_exit(
    exit_code: Option<i32>,
) -> Result<ProcessGroupProbeStatus, OracleError> {
    match exit_code {
        Some(0) => Ok(ProcessGroupProbeStatus::Alive),
        Some(1) => Ok(ProcessGroupProbeStatus::Dead),
        _ => Err(OracleError::StateMismatch { field: "process_group_probe_error" }),
    }
}

/// Probe whether any member of the Unix process group led by `pgid` is alive
/// using POSIX-portable `kill -0 -<pgid>` (compatible with both `dash` and
/// `bash`) with a bounded 5 s deadline.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] if `shell` cannot spawn, does not
/// answer within the deadline, or exits with a status other than `0` (alive)
/// or `1` (no such process group).
#[cfg(all(feature = "adapters", unix))]
pub fn probe_process_group_alive(
    shell: &str,
    pgid: u32,
) -> Result<ProcessGroupProbeStatus, OracleError> {
    probe_process_group_alive_with_timeout(shell, pgid, core::time::Duration::from_secs(5))
}

/// Bounded implementation of [`probe_process_group_alive`] with an explicit
/// wall-clock deadline.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] if `shell` cannot spawn, exceeds
/// `timeout`, or exits with a status other than `0` (alive) or `1` (dead).
#[cfg(all(feature = "adapters", unix))]
pub fn probe_process_group_alive_with_timeout(
    shell: &str,
    pgid: u32,
    timeout: core::time::Duration,
) -> Result<ProcessGroupProbeStatus, OracleError> {
    let exit_code = symbiote_adapter_cli::probe_helper_exit_code(
        shell,
        &["-c", &format!("kill -0 -{pgid} 2>/dev/null")],
        timeout,
    )
    .map_err(|err| {
        if err.kind() == std::io::ErrorKind::TimedOut {
            OracleError::StateMismatch { field: "process_group_probe_timeout" }
        } else {
            OracleError::StateMismatch { field: "process_group_probe_spawn" }
        }
    })?;
    classify_process_group_probe_exit(exit_code)
}

/// Collect every relative path referenced by `argv` (either as a standalone
/// token or the value half of `--flag=value`) that does not currently exist on
/// disk.
///
/// Scoping leak checks to these command-derived paths ensures concurrent
/// unrelated processes writing in the working directory never cause false
/// positives while catching stray writes by the invoked command.
#[must_use]
pub fn collect_absent_relative_paths(argv: &[String]) -> Vec<std::path::PathBuf> {
    argv.iter()
        .flat_map(|token| [Some(token.as_str()), token.split_once('=').map(|(_, value)| value)])
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_relative() && !path.exists())
        .collect()
}

/// Fail closed if any previously absent scoped path in `absent_paths` was created.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] when any scoped path now exists.
pub fn check_scoped_paths_not_created(
    absent_paths: &[std::path::PathBuf],
) -> Result<(), OracleError> {
    if absent_paths.iter().any(|path| path.exists()) {
        Err(OracleError::StateMismatch { field: "scoped_path_leaked_outside_scratch" })
    } else {
        Ok(())
    }
}

/// Verify that an observed child-process working directory matches `expected`.
///
/// # Errors
///
/// Returns [`OracleError::WorkingDirMismatch`] when `expected != observed`.
pub fn check_working_dir_contract(
    expected: Option<&str>,
    observed: Option<&str>,
) -> Result<(), OracleError> {
    if expected == observed {
        Ok(())
    } else {
        Err(OracleError::WorkingDirMismatch {
            expected: expected.map(str::to_owned),
            observed: observed.map(str::to_owned),
        })
    }
}

/// Observed aggregate fault-injection counts collected across a DST chaos sweep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FaultFiredCounts {
    /// Mid-flight `Coordinator` crash recoveries executed.
    pub crashes: usize,
    /// Transient `EventLogStore` persistence faults injected and recovered.
    pub store_faults: usize,
    /// Guarded `InDoubt` `Job` retries executed.
    pub retries: usize,
    /// Cooperative cancellation races exercised.
    pub cancel_races: usize,
    /// Inadmissible `Splice` proposals rejected.
    pub splices_rejected: usize,
    /// Protocol-hostile or stale worker reports refused.
    pub reports_refused: usize,
}

/// Minimum fault-fired thresholds enforced by [`check_min_faults_fired`] so
/// chaos sweeps cannot pass vacuously with zero faults exercised.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FaultFiredFloor {
    /// Minimum required crash recoveries.
    pub min_crashes: usize,
    /// Minimum required transient store faults.
    pub min_store_faults: usize,
    /// Minimum required `InDoubt` retries.
    pub min_retries: usize,
    /// Minimum required cooperative cancel races.
    pub min_cancel_races: usize,
    /// Minimum required `Splice` rejections.
    pub min_splices_rejected: usize,
    /// Minimum required refused worker reports.
    pub min_reports_refused: usize,
}

impl FaultFiredFloor {
    /// Derive default minimum fault-fired floors for a continuous chaos sweep of
    /// `seed_count` seeds under `profile`.
    ///
    /// Sweeps of fewer than `10` seeds return zero floors (small unit sweeps may
    /// legitimately miss a low-probability class); sweeps of `10` or more seeds
    /// require at least one firing for every non-zero fault class in `profile`.
    #[inline]
    #[must_use]
    pub const fn for_chaos_sweep(profile: FaultProfile, seed_count: u64) -> Self {
        if seed_count < 10 {
            return Self {
                min_crashes: 0,
                min_store_faults: 0,
                min_retries: 0,
                min_cancel_races: 0,
                min_splices_rejected: 0,
                min_reports_refused: 0,
            };
        }
        Self {
            min_crashes: if profile.crash_recover_pct.is_nonzero() { 1 } else { 0 },
            min_store_faults: if profile.store_fault_pct.is_nonzero() { 1 } else { 0 },
            min_retries: if profile.in_doubt_pct.is_nonzero() { 1 } else { 0 },
            min_cancel_races: if profile.cancel_race_pct.is_nonzero() { 1 } else { 0 },
            min_splices_rejected: if profile.oversized_splice_pct.is_nonzero() { 1 } else { 0 },
            min_reports_refused: if profile.has_any_fault() { 1 } else { 0 },
        }
    }
}

/// Verify that every observed fault count in `observed` meets or exceeds `floor`.
///
/// # Errors
///
/// Returns [`OracleError::InsufficientFaultsFired`] on the first under-exercised fault class.
pub const fn check_min_faults_fired(
    observed: FaultFiredCounts,
    floor: FaultFiredFloor,
) -> Result<(), OracleError> {
    if observed.crashes < floor.min_crashes {
        return Err(OracleError::InsufficientFaultsFired {
            fault_class: "crashes",
            observed: observed.crashes,
            minimum: floor.min_crashes,
        });
    }
    if observed.store_faults < floor.min_store_faults {
        return Err(OracleError::InsufficientFaultsFired {
            fault_class: "store_faults",
            observed: observed.store_faults,
            minimum: floor.min_store_faults,
        });
    }
    if observed.retries < floor.min_retries {
        return Err(OracleError::InsufficientFaultsFired {
            fault_class: "retries",
            observed: observed.retries,
            minimum: floor.min_retries,
        });
    }
    if observed.cancel_races < floor.min_cancel_races {
        return Err(OracleError::InsufficientFaultsFired {
            fault_class: "cancel_races",
            observed: observed.cancel_races,
            minimum: floor.min_cancel_races,
        });
    }
    if observed.splices_rejected < floor.min_splices_rejected {
        return Err(OracleError::InsufficientFaultsFired {
            fault_class: "splices_rejected",
            observed: observed.splices_rejected,
            minimum: floor.min_splices_rejected,
        });
    }
    if observed.reports_refused < floor.min_reports_refused {
        return Err(OracleError::InsufficientFaultsFired {
            fault_class: "reports_refused",
            observed: observed.reports_refused,
            minimum: floor.min_reports_refused,
        });
    }
    Ok(())
}

fn verify_context_entries_bijection<Item: Clone + Eq + Hash + ContextItemBytes>(
    entries: Vec<(ContextId, Context<Item>)>,
) -> Result<(), OracleError> {
    if ContextStore::from_entries(entries).is_err() {
        return Err(OracleError::StateMismatch { field: "context_store_bijection" });
    }
    Ok(())
}

type ProjectedSessionSummary =
    (SessionStatus, ContextId, ContextId, CoordinatorSteeringState, SessionLateNotificationCount);

struct FactDerivedProjection {
    run_salt: Option<SessionRunSalt>,
    highest_revision: RevisionId,
    late_notifications: BTreeMap<JobId, Vec<EventId>>,
    session_late_notification_count: SessionLateNotificationCount,
    retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
    current_retry_evidence: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
    steering_state: CoordinatorSteeringState,
    pending_guidance: Vec<SteeringGuidance>,
    session_pending_guidance: BTreeMap<SessionId, Vec<SteeringGuidance>>,
    job_consumed_guidance: BTreeMap<JobId, Vec<SteeringGuidance>>,
    sessions: BTreeMap<SessionId, ProjectedSessionSummary>,
    context_owners: BTreeMap<ContextId, SessionId>,
}

impl FactDerivedProjection {
    fn from_accepted(accepted: &[Accepted<Fact>]) -> Self {
        let mut acc = FactProjectionAccumulator::default();
        for event in accepted {
            acc.apply(event);
        }
        acc.finish()
    }
}

#[derive(Default)]
struct FactProjectionAccumulator {
    first_session: Option<SessionId>,
    run_salt: Option<SessionRunSalt>,
    highest_revision: Option<RevisionId>,
    late_notifications: BTreeMap<JobId, Vec<EventId>>,
    retry_evidence_events: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
    current_retry_evidence: BTreeMap<JobId, BTreeMap<EventId, RetrySafetyEvidence>>,
    steering_state: Option<CoordinatorSteeringState>,
    pending_guidance: Vec<SteeringGuidance>,
    session_pending_guidance: BTreeMap<SessionId, Vec<SteeringGuidance>>,
    job_consumed_guidance: BTreeMap<JobId, Vec<SteeringGuidance>>,
    context_owners: BTreeMap<ContextId, SessionId>,
    job_owners: BTreeMap<JobId, SessionId>,
    session_heads: BTreeMap<SessionId, (CausalDepth, EventId, ContextId)>,
    sessions: BTreeMap<SessionId, ProjectedSessionSummary>,
}

impl FactProjectionAccumulator {
    fn advance_session_head(&mut self, sid: SessionId, event: &Accepted<Fact>, ctx: ContextId) {
        let _ = self.context_owners.insert(ctx, sid);
        if let Some(head_slot) = self.session_heads.get_mut(&sid)
            && should_advance_session_head(head_slot.0, head_slot.1, event.depth(), event.id())
        {
            *head_slot = (event.depth(), event.id(), ctx);
            let _ = self.sessions.entry(sid).and_modify(|entry| {
                entry.2 = ctx;
            });
        }
    }

    fn record_late_notification(&mut self, event_id: EventId, job: JobId) {
        self.late_notifications.entry(job).or_default().push(event_id);
        self.job_owners.get(&job).copied().into_iter().for_each(|sid| {
            let _ = self.sessions.entry(sid).and_modify(|entry| {
                entry.4 = entry.4.increment().unwrap_or(SessionLateNotificationCount::MAX);
            });
        });
    }

    fn apply(&mut self, event: &Accepted<Fact>) {
        match event.payload() {
            Fact::SessionStarted { session, initial_context_id, run_salt: salt, .. } => {
                if self.first_session.is_none() {
                    self.first_session = Some(*session);
                    self.run_salt = *salt;
                }
                let _ = self.context_owners.insert(*initial_context_id, *session);
                let _ = self
                    .session_heads
                    .insert(*session, (event.depth(), event.id(), *initial_context_id));
                let _ = self.sessions.insert(
                    *session,
                    (
                        SessionStatus::Active,
                        *initial_context_id,
                        *initial_context_id,
                        CoordinatorSteeringState::Running,
                        SessionLateNotificationCount::ZERO,
                    ),
                );
            }
            Fact::SessionCompleted { session, .. } => {
                let _ = self.sessions.entry(*session).and_modify(|e| {
                    e.0 = SessionStatus::Completed;
                });
            }
            Fact::SessionCancelled { session, .. } => {
                let _ = self.sessions.entry(*session).and_modify(|e| {
                    e.0 = SessionStatus::Cancelled;
                });
            }
            Fact::ContextUpdated { session, context_id, .. } => {
                self.advance_session_head(*session, event, *context_id);
            }
            Fact::JobCreated { job, input_tokens, .. } => {
                let _ = input_tokens
                    .first()
                    .and_then(|(_, tok)| self.context_owners.get(tok.data()).copied())
                    .and_then(|sid| self.job_owners.insert(*job, sid));
            }
            Fact::CompositeEntered { consumed_tokens, entry_context_id, .. } => {
                consumed_tokens
                    .first()
                    .and_then(|tok| self.context_owners.get(tok.data()).copied())
                    .into_iter()
                    .for_each(|sid| self.advance_session_head(sid, event, *entry_context_id));
            }
            Fact::SpliceAdmitted { new_revision, .. } => {
                let current = self.highest_revision.unwrap_or(INITIAL_REVISION_ID);
                self.highest_revision = Some(current.max(*new_revision));
            }
            Fact::LateNotificationRecorded { job, .. } => {
                self.record_late_notification(event.id(), *job);
            }
            Fact::RetryEvidenceRecorded { job, evidence, .. } => {
                let _ = self
                    .retry_evidence_events
                    .entry(*job)
                    .or_default()
                    .insert(event.id(), *evidence);
                let _ = self
                    .current_retry_evidence
                    .entry(*job)
                    .or_default()
                    .insert(event.id(), *evidence);
            }
            Fact::JobSucceeded { job, output_context_id, .. } => {
                drop(self.current_retry_evidence.remove(job));
                self.job_owners.get(job).copied().into_iter().for_each(|sid| {
                    self.advance_session_head(sid, event, *output_context_id);
                });
            }
            Fact::JobInDoubt { job, .. }
            | Fact::JobRunning { job, .. }
            | Fact::JobFailed { job, .. }
            | Fact::JobCancelled { job, .. }
            | Fact::CancelAcknowledged { job, .. } => {
                drop(self.current_retry_evidence.remove(job));
            }
            Fact::JobRetried { superseded, replacement, .. } => {
                drop(self.current_retry_evidence.remove(superseded));
                let _ = self
                    .job_owners
                    .get(superseded)
                    .copied()
                    .and_then(|sid| self.job_owners.insert(*replacement, sid));
            }
            Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::JobSubmitted { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::CancelRequested { .. }
            | Fact::SpliceRejected { .. } => self.apply_steering_or_submission(event),
        }
    }

    fn apply_steering_or_submission(&mut self, event: &Accepted<Fact>) {
        match event.payload() {
            Fact::AdmissionsPaused { session: None, .. } => {
                self.steering_state = Some(CoordinatorSteeringState::Paused);
            }
            Fact::AdmissionsPaused { session: Some(sid), .. } => {
                let _ = self.sessions.entry(*sid).and_modify(|e| {
                    e.3 = CoordinatorSteeringState::Paused;
                });
            }
            Fact::AdmissionsResumed { session: None, .. } => {
                self.steering_state = Some(CoordinatorSteeringState::Running);
            }
            Fact::AdmissionsResumed { session: Some(sid), .. } => {
                let _ = self.sessions.entry(*sid).and_modify(|e| {
                    e.3 = CoordinatorSteeringState::Running;
                });
            }
            Fact::SteeringGuidanceQueued { session: None, guidance, .. } => {
                self.pending_guidance.push(guidance.clone());
            }
            Fact::SteeringGuidanceQueued { session: Some(sid), guidance, .. } => {
                self.session_pending_guidance.entry(*sid).or_default().push(guidance.clone());
            }
            Fact::JobSubmitted { job, consumed_guidance_count: Some(_), .. } => {
                let drained = self
                    .job_owners
                    .get(job)
                    .and_then(|sid| {
                        self.session_pending_guidance
                            .get_mut(sid)
                            .filter(|q| !q.is_empty())
                            .map(core::mem::take)
                    })
                    .unwrap_or_else(|| core::mem::take(&mut self.pending_guidance));
                drop(self.job_consumed_guidance.insert(*job, drained));
            }
            Fact::SessionStarted { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. }
            | Fact::JobCreated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { consumed_guidance_count: None, .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. } => {}
        }
    }

    fn finish(mut self) -> FactDerivedProjection {
        self.session_pending_guidance.retain(|_, q| !q.is_empty());
        for ids in self.late_notifications.values_mut() {
            ids.sort();
        }
        let session_late_notification_count = self
            .first_session
            .and_then(|sid| self.sessions.get(&sid).map(|entry| entry.4))
            .unwrap_or(SessionLateNotificationCount::ZERO);
        FactDerivedProjection {
            run_salt: self.run_salt,
            highest_revision: self.highest_revision.unwrap_or(INITIAL_REVISION_ID),
            late_notifications: self.late_notifications,
            session_late_notification_count,
            retry_evidence_events: self.retry_evidence_events,
            current_retry_evidence: self.current_retry_evidence,
            steering_state: self.steering_state.unwrap_or(CoordinatorSteeringState::Running),
            pending_guidance: self.pending_guidance,
            session_pending_guidance: self.session_pending_guidance,
            job_consumed_guidance: self.job_consumed_guidance,
            sessions: self.sessions,
            context_owners: self.context_owners,
        }
    }
}

fn verify_view_projection_against_facts(
    accepted: &[Accepted<Fact>],
    fp: &StateFingerprint,
    late_counts: &BTreeMap<JobId, usize>,
    retry_counts: &BTreeMap<JobId, usize>,
) -> Result<(), OracleError> {
    let expected = FactDerivedProjection::from_accepted(accepted);
    if fp.run_salt != expected.run_salt {
        return Err(OracleError::StateMismatch { field: "run_salt" });
    }
    if fp.highest_revision != expected.highest_revision {
        return Err(OracleError::StateMismatch { field: "highest_revision" });
    }
    if fp.session_late_notification_count != expected.session_late_notification_count {
        return Err(OracleError::StateMismatch { field: "session_late_notification_count" });
    }
    if fp.late_notifications != expected.late_notifications {
        return Err(OracleError::StateMismatch { field: "late_notifications" });
    }
    let expected_late_counts: BTreeMap<JobId, usize> = fp
        .jobs
        .keys()
        .map(|&job| {
            let count =
                expected.late_notifications.get(&job).map_or(LateNotificationCount::ZERO, |ids| {
                    ids.iter().fold(LateNotificationCount::ZERO, |acc, _| {
                        acc.increment().unwrap_or(LateNotificationCount::MAX)
                    })
                });
            (job, count.as_usize())
        })
        .collect();
    if late_counts != &expected_late_counts {
        return Err(OracleError::StateMismatch { field: "late_notification_count" });
    }
    if fp.retry_evidence_events != expected.retry_evidence_events {
        return Err(OracleError::StateMismatch { field: "retry_evidence_events" });
    }
    if fp.current_retry_evidence != expected.current_retry_evidence {
        return Err(OracleError::StateMismatch { field: "current_retry_evidence" });
    }
    let expected_retry_counts: BTreeMap<JobId, usize> = fp
        .jobs
        .keys()
        .map(|&job| {
            let count = expected.current_retry_evidence.get(&job).map_or(
                RetryEvidenceCount::ZERO,
                |entries| {
                    entries.keys().fold(RetryEvidenceCount::ZERO, |acc, _| {
                        acc.increment().unwrap_or(RetryEvidenceCount::MAX)
                    })
                },
            );
            (job, count.as_usize())
        })
        .collect();
    if retry_counts != &expected_retry_counts {
        return Err(OracleError::StateMismatch { field: "retry_evidence_count" });
    }
    if fp.steering_state != expected.steering_state {
        return Err(OracleError::StateMismatch { field: "steering_state" });
    }
    if fp.pending_guidance != expected.pending_guidance {
        return Err(OracleError::StateMismatch { field: "pending_guidance" });
    }
    if fp.session_pending_guidance != expected.session_pending_guidance {
        return Err(OracleError::StateMismatch { field: "session_pending_guidance" });
    }
    if fp.job_consumed_guidance != expected.job_consumed_guidance {
        return Err(OracleError::StateMismatch { field: "job_consumed_guidance" });
    }
    if fp.context_owners != expected.context_owners {
        return Err(OracleError::StateMismatch { field: "context_owners" });
    }
    let observed_sessions: BTreeMap<SessionId, ProjectedSessionSummary> = fp
        .sessions
        .iter()
        .map(|(&sid, rec)| {
            (
                sid,
                (
                    rec.status,
                    rec.initial_context_id,
                    rec.head,
                    rec.steering_state,
                    rec.late_notification_count,
                ),
            )
        })
        .collect();
    if observed_sessions != expected.sessions {
        return Err(OracleError::StateMismatch { field: "sessions" });
    }
    Ok(())
}

type HeadLookupEntry = (SessionId, ContextId, Option<(SessionId, ContextId)>);

#[derive(Debug, Clone)]
struct SessionContextAudit {
    sessions: Vec<SessionRecord>,
    context_owners: BTreeMap<ContextId, SessionId>,
    head_lookups: Vec<HeadLookupEntry>,
    marking_tokens: Vec<(Option<SessionId>, ContextId)>,
    job_tokens: Vec<(SessionId, ContextId)>,
}

fn verify_session_context_audit(audit: &SessionContextAudit) -> Result<(), OracleError> {
    let mut session_ids = BTreeSet::new();
    for rec in &audit.sessions {
        let _ = session_ids.insert(rec.session_id);
        if audit.context_owners.get(&rec.initial_context_id).copied() != Some(rec.session_id) {
            return Err(OracleError::StateMismatch { field: "session_initial_context_owner" });
        }
        if audit.context_owners.get(&rec.head).copied() != Some(rec.session_id) {
            return Err(OracleError::StateMismatch { field: "session_head_context_owner" });
        }
    }
    for &(sid, head, observed) in &audit.head_lookups {
        if observed != Some((sid, head)) {
            return Err(OracleError::StateMismatch { field: "session_head_reverse_lookup" });
        }
    }
    for &owner_sid in audit.context_owners.values() {
        if !session_ids.contains(&owner_sid) {
            return Err(OracleError::StateMismatch { field: "dangling_context_owner" });
        }
    }
    for &(scope_sid, ctx_id) in &audit.marking_tokens {
        let Some(&tok_sid) = audit.context_owners.get(&ctx_id) else {
            return Err(OracleError::StateMismatch { field: "unowned_marking_token" });
        };
        if scope_sid.is_some_and(|expected_sid| tok_sid != expected_sid) {
            return Err(OracleError::StateMismatch { field: "scope_session_mismatch" });
        }
    }
    for &(job_sid, ctx_id) in &audit.job_tokens {
        if audit.context_owners.get(&ctx_id).copied() != Some(job_sid) {
            return Err(OracleError::StateMismatch { field: "job_token_session_mismatch" });
        }
    }
    Ok(())
}

/// Independently verify multi-session `Session -> head: ContextId` and total
/// `ContextId -> SessionId` reverse-lookup invariants across all sessions, markings,
/// scopes, and jobs in `view`.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] naming the violated multi-session invariant.
pub fn check_session_context_invariants(view: ExecutionView<'_>) -> Result<(), OracleError> {
    let sessions = view.sessions();
    let head_lookups = sessions
        .iter()
        .map(|rec| (rec.session_id, rec.head, view.session_head_for_context(rec.head)))
        .collect();
    let mut marking_tokens = Vec::new();
    for rollup in view.scope_rollup() {
        let active_marking = view.scope_marking(rollup.scope_id).into_iter();
        let cont_markings = view
            .scope_continuations(rollup.scope_id)
            .into_iter()
            .filter_map(|(rev, _)| view.scope_continuation_marking(rollup.scope_id, rev));
        for marking in active_marking.chain(cont_markings) {
            for (_, tokens) in marking.places() {
                marking_tokens.extend(tokens.iter().map(|tok| (rollup.session_id, *tok.data())));
            }
        }
    }
    let job_tokens = collect_materialized_job_ids(view)
        .into_iter()
        .filter_map(|job_id| view.job(job_id))
        .flat_map(|rec| rec.input_tokens.iter().map(move |(_, tok)| (rec.session_id, *tok.data())))
        .collect();
    let audit = SessionContextAudit {
        sessions: sessions.into_iter().cloned().collect(),
        context_owners: view.context_owners().clone(),
        head_lookups,
        marking_tokens,
        job_tokens,
    };
    verify_session_context_audit(&audit)
}

fn check_view_projection_parity(
    view: ExecutionView<'_>,
    fp: &StateFingerprint,
) -> Result<(), OracleError> {
    let late_counts: BTreeMap<JobId, usize> = fp
        .jobs
        .keys()
        .filter_map(|&job| view.late_notification_count(job).map(|count| (job, count.as_usize())))
        .collect();
    let retry_counts: BTreeMap<JobId, usize> = fp
        .jobs
        .keys()
        .filter_map(|&job| view.retry_evidence_count(job).map(|count| (job, count.as_usize())))
        .collect();
    verify_view_projection_against_facts(
        view.event_log().accepted(),
        fp,
        &late_counts,
        &retry_counts,
    )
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
    check_cancel_lineage(*view)
        .and_then(|()| check_splice_isolation(*view))
        .and_then(|()| check_session_context_invariants(*view))
        .and_then(|()| {
            let admitted = view.admission_count();
            if admitted > capacity.as_usize() {
                return Err(OracleError::CapacityExceeded { admitted, capacity });
            }

            let accepted_ids: Vec<EventId> =
                view.event_log().accepted().iter().map(Accepted::id).collect();
            let rejected_ids: Vec<EventId> = view.event_log().rejected().iter().copied().collect();
            let live_fp = StateFingerprint::from_view(view);

            check_view_projection_parity(*view, &live_fp)
                .and_then(|()| check_disjoint_event_ids(&accepted_ids, &rejected_ids))
                .and_then(|()| {
                    ExecutionState::replay(view.event_log().accepted())
                        .map_err(OracleError::ReplayFailed)
                })
                .and_then(|replayed| {
                    let replayed_view = replayed.view();
                    let replayed_fp = StateFingerprint::from_view(&replayed_view);
                    check_view_projection_parity(replayed_view, &replayed_fp)
                        .and_then(|()| check_fingerprint_match(&live_fp, &replayed_fp))
                })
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
    check_cancel_lineage(*view)
        .and_then(|()| check_splice_isolation(*view))
        .and_then(|()| check_session_context_invariants(*view))
        .and_then(|()| {
            let admitted = view.admission_count();
            if admitted > capacity.as_usize() {
                return Err(OracleError::CapacityExceeded { admitted, capacity });
            }
            verify_context_entries_bijection(contexts.entries()).and_then(|()| {
                let accepted_ids: Vec<EventId> =
                    view.event_log().accepted().iter().map(Accepted::id).collect();
                let rejected_ids: Vec<EventId> =
                    view.event_log().rejected().iter().copied().collect();
                let live_fp = StateFingerprint::from_view(view);

                check_view_projection_parity(*view, &live_fp)
                    .and_then(|()| check_disjoint_event_ids(&accepted_ids, &rejected_ids))
                    .and_then(|()| {
                        ExecutionState::replay_with_contexts(view.event_log().accepted(), contexts)
                            .map_err(OracleError::ReplayFailed)
                    })
                    .and_then(|replayed| {
                        let replayed_view = replayed.view();
                        let replayed_fp = StateFingerprint::from_view(&replayed_view);
                        check_view_projection_parity(replayed_view, &replayed_fp)
                            .and_then(|()| check_fingerprint_match(&live_fp, &replayed_fp))
                    })
            })
        })
}

enum WorkerReportFactKind {
    JobSucceeded { job: JobId, outcome: GuardTag, has_proposed_expansion: bool },
    ValidationRejected { job: JobId },
    OtherWorkerReport { job: JobId },
}

impl WorkerReportFactKind {
    const fn job(&self) -> JobId {
        match self {
            Self::JobSucceeded { job, .. }
            | Self::ValidationRejected { job }
            | Self::OtherWorkerReport { job } => *job,
        }
    }
}

const fn classify_worker_report_fact(fact: &Fact) -> Option<WorkerReportFactKind> {
    match fact {
        Fact::JobSucceeded { job, outcome, proposed_expansion, .. } => {
            Some(WorkerReportFactKind::JobSucceeded {
                job: *job,
                outcome: *outcome,
                has_proposed_expansion: proposed_expansion.is_some(),
            })
        }
        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. } => {
            Some(WorkerReportFactKind::ValidationRejected { job: *job })
        }
        Fact::JobRunning { job, .. }
        | Fact::JobInDoubt { job, .. }
        | Fact::RetryEvidenceRecorded { job, .. }
        | Fact::CancelAcknowledged { job, .. }
        | Fact::JobFailed {
            job,
            reason: FailureKind::CapabilityError | FailureKind::TimedOut | FailureKind::Cancelled,
            ..
        }
        | Fact::JobCancelled { job, .. }
        | Fact::LateNotificationRecorded { job, .. } => {
            Some(WorkerReportFactKind::OtherWorkerReport { job: *job })
        }
        Fact::SessionStarted { .. }
        | Fact::SessionCompleted { .. }
        | Fact::SessionCancelled { .. }
        | Fact::ContextUpdated { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. } => None,
    }
}

fn is_resolved_pattern_compatible(
    expansion_identity: Option<&ExpansionProposalIdentity>,
    resolved_pattern: Option<&(PatternId, PatternVersion)>,
) -> bool {
    let Some((resolved_id, resolved_ver)) = resolved_pattern else {
        return true;
    };
    match expansion_identity {
        Some(ExpansionProposalIdentity::PatternRef { id, version }) => {
            id == resolved_id && version.is_none_or(|ver| ver == *resolved_ver)
        }
        Some(ExpansionProposalIdentity::None | ExpansionProposalIdentity::Inline) | None => false,
    }
}

fn is_worker_report_metadata_consistent(
    kind: &WorkerReportFactKind,
    meta: &AcceptedReportMetadata,
) -> bool {
    if meta.report_digest.is_none()
        || meta.job_report_cursor.is_some_and(|(cursor_job, _)| cursor_job != kind.job())
    {
        return false;
    }
    match kind {
        WorkerReportFactKind::JobSucceeded { outcome, has_proposed_expansion, .. } => {
            let outcome_ok = meta.succeeded_outcome == Some(*outcome);
            let expansion_ok =
                meta.expansion_identity.as_ref().is_some_and(|exp_id| match exp_id {
                    ExpansionProposalIdentity::None => !*has_proposed_expansion,
                    ExpansionProposalIdentity::Inline
                    | ExpansionProposalIdentity::PatternRef { .. } => *has_proposed_expansion,
                });
            outcome_ok
                && expansion_ok
                && is_resolved_pattern_compatible(
                    meta.expansion_identity.as_ref(),
                    meta.resolved_pattern.as_ref(),
                )
        }
        WorkerReportFactKind::ValidationRejected { .. } => {
            meta.expansion_identity.is_some() == meta.succeeded_outcome.is_some()
                && is_resolved_pattern_compatible(
                    meta.expansion_identity.as_ref(),
                    meta.resolved_pattern.as_ref(),
                )
        }
        WorkerReportFactKind::OtherWorkerReport { .. } => {
            meta.expansion_identity.is_none()
                && meta.resolved_pattern.is_none()
                && meta.succeeded_outcome.is_none()
        }
    }
}

/// Verify that `store.load_snapshot()` succeeds and matches the live `view`
/// across accepted `Fact` sequence, permanently rejected `EventId` set,
/// persisted worker-report metadata, and sequenced worker report cursors.
///
/// # Errors
///
/// Returns [`OracleError::StoreLoadFailed`] when `store.load_snapshot()` fails,
/// or [`OracleError::StoreSnapshotMismatch`] when the persisted snapshot,
/// report metadata, or job report cursors diverge from `view.event_log()`.
pub fn check_store_parity(
    view: &ExecutionView<'_>,
    store: &impl EventLogStore,
) -> Result<(), OracleError> {
    check_store_parity_dyn(*view, store)
}

fn check_store_parity_dyn(
    view: ExecutionView<'_>,
    store: &dyn EventLogStore,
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
    let persisted_cursors = store.job_report_cursors();
    let mut worker_report_counts: BTreeMap<JobId, u64> = BTreeMap::new();
    for ev in view.event_log().accepted() {
        let metadata = store.accepted_report_metadata(ev.id());
        if let Some(kind) = classify_worker_report_fact(ev.payload())
            && *ev.id().producer() == WORKER_PRODUCER.as_u16()
        {
            let Some(meta) = metadata else {
                return Err(OracleError::StoreSnapshotMismatch {
                    detail: "accepted_report_metadata",
                });
            };
            if !is_worker_report_metadata_consistent(&kind, &meta) {
                return Err(OracleError::StoreSnapshotMismatch {
                    detail: "accepted_report_metadata",
                });
            }
            if let Some((cursor_job, next_cursor)) = meta.job_report_cursor
                && persisted_cursors
                    .get(&cursor_job)
                    .is_none_or(|&persisted| persisted < next_cursor)
            {
                return Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" });
            }
            let count = worker_report_counts.entry(kind.job()).or_insert(0);
            *count = count.saturating_add(1);
        } else if metadata.is_some() {
            return Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" });
        }
    }
    for (&job, &persisted_cursor) in &persisted_cursors {
        let accepted_reports = worker_report_counts.get(&job).copied().unwrap_or(0);
        let min_expected = JobReportSeq::try_from_u64(accepted_reports.saturating_add(1))
            .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
        if persisted_cursor < min_expected {
            return Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" });
        }
    }
    Ok(())
}

/// Verify that `submitted_batch` obeys the ranked-prefix admission contract
/// against `pre_view` and `policy` using an independent reference ordering over
/// explicit `(ranker.rank(job), job.causal_depth, job.job_id)` tuples.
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
    let remaining_capacity =
        policy.capacity().as_usize().saturating_sub(pre_view.admission_count());
    if submitted_batch.len() > remaining_capacity {
        return Err(OracleError::RankedPrefixViolation { submitted: submitted_batch.to_vec() });
    }
    let mut expected: Vec<(R::Key, CausalDepth, JobId)> = pre_view
        .submittable_created_jobs()
        .iter()
        .map(|job| (policy.ranker().rank(job), job.causal_depth, job.job_id))
        .collect();
    expected.sort();
    if expected
        .iter()
        .take(submitted_batch.len())
        .map(|&(_, _, job_id)| job_id)
        .eq(submitted_batch.iter().copied())
    {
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
/// `JobId` violated the independent ranked-prefix admission contract.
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
    ExecutionState::replay(prefix)
        .map_err(OracleError::ReplayFailed)
        .and_then(|pre_state| check_ranked_prefix(&pre_state.view(), policy, &[*job]))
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
    let baseline_view = baseline.view();
    let baseline_fp = StateFingerprint::from_view(&baseline_view);
    check_view_projection_parity(baseline_view, &baseline_fp).and_then(|()| {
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
                        let trial_view = replayed.view();
                        let trial_fp = StateFingerprint::from_view(&trial_view);
                        check_view_projection_parity(trial_view, &trial_fp)
                            .and_then(|()| check_fingerprint_match(&baseline_fp, &trial_fp))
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
    let baseline_view = baseline.view();
    let baseline_fp = StateFingerprint::from_view(&baseline_view);
    check_view_projection_parity(baseline_view, &baseline_fp).and_then(|()| {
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
                        let trial_view = replayed.view();
                        let trial_fp = StateFingerprint::from_view(&trial_view);
                        check_view_projection_parity(trial_view, &trial_fp)
                            .and_then(|()| check_fingerprint_match(&baseline_fp, &trial_fp))
                    })
            })
            .map(|()| ConfluenceReport {
                seed: SimSeed(seed),
                trials_passed: trials,
                accepted_events: snapshot.accepted.len(),
                distinct_linearizations: distinct.len(),
                fingerprint: baseline_fp,
            })
    })
}

fn verify_submitted_record(
    job: JobId,
    expected: Option<&ArtifactDigest>,
    record: Option<&JobRecord>,
) -> Result<(), OracleError> {
    let Some(record) = record else {
        return Err(OracleError::ProducerProvenanceMismatch {
            job,
            detail: "submitted job missing from ExecutionView".to_owned(),
        });
    };
    if record.producer_descriptor_id.as_ref() != expected {
        return Err(OracleError::ProducerProvenanceMismatch {
            job,
            detail: "JobRecord.producer_descriptor_id diverged from Fact::JobSubmitted".to_owned(),
        });
    }
    Ok(())
}

/// Independently verify every `Fact::JobSubmitted.producer_descriptor_id` in `view`
/// matches its derived `JobRecord` and resolves cleanly with intact content digest
/// from `artifacts`, returning the count of resolved descriptors.
///
/// # Errors
///
/// Returns [`OracleError::ProducerProvenanceMismatch`] if any job record disagrees
/// with its `Fact::JobSubmitted` digest or if the referenced artifact is missing,
/// corrupted, unsupported, or fails canonical digest parity.
pub fn verify_producer_provenance<A: ArtifactStore>(
    view: &ExecutionView<'_>,
    artifacts: &A,
) -> Result<usize, OracleError> {
    verify_producer_provenance_dyn(*view, artifacts)
}

pub(crate) fn verify_producer_provenance_dyn(
    view: ExecutionView<'_>,
    artifacts: &dyn ArtifactStore,
) -> Result<usize, OracleError> {
    let mut resolved = 0usize;
    for accepted in view.event_log().accepted() {
        let Fact::JobSubmitted { job, producer_descriptor_id, .. } = accepted.payload() else {
            continue;
        };
        verify_submitted_record(*job, producer_descriptor_id.as_ref(), view.job(*job)).and_then(
            |()| {
                if let Some(digest) = producer_descriptor_id {
                    verify_producer_artifact(*job, digest, artifacts).map(|()| {
                        resolved += 1;
                    })
                } else {
                    Ok(())
                }
            },
        )?;
    }
    Ok(resolved)
}

fn verify_referenced_artifact(
    job: JobId,
    label: &'static str,
    digest: &ArtifactDigest,
    artifacts: &dyn ArtifactStore,
) -> Result<(), OracleError> {
    match artifacts.get(digest) {
        ArtifactLookup::Available(bytes) => {
            if ArtifactDigest::from_bytes(&bytes).ok().as_ref() != Some(digest) {
                return Err(OracleError::ProducerProvenanceMismatch {
                    job,
                    detail: format!(
                        "referenced {label} artifact {digest} bytes failed digest verification"
                    ),
                });
            }
            Ok(())
        }
        ArtifactLookup::Unavailable(status) => Err(OracleError::ProducerProvenanceMismatch {
            job,
            detail: format!("referenced {label} artifact {digest} unavailable: {status}"),
        }),
    }
}

fn load_producer_descriptor(
    artifacts: &dyn ArtifactStore,
    digest: &ArtifactDigest,
) -> ProducerDescriptorLookup {
    #[cfg(feature = "file-store")]
    {
        ProducerDescriptor::load_from(artifacts, digest)
    }
    #[cfg(not(feature = "file-store"))]
    {
        ProducerDescriptor::load_canonical_from(artifacts, digest)
    }
}

fn verify_producer_artifact(
    job: JobId,
    digest: &ArtifactDigest,
    artifacts: &dyn ArtifactStore,
) -> Result<(), OracleError> {
    match load_producer_descriptor(artifacts, digest) {
        ProducerDescriptorLookup::Available(descriptor) => {
            if descriptor.content_digest().ok().as_ref() != Some(digest) {
                return Err(OracleError::ProducerProvenanceMismatch {
                    job,
                    detail: format!("decoded descriptor canonical digest mismatch for {digest}"),
                });
            }
            if let Some(instruction_digest) = descriptor.instruction_digest() {
                verify_referenced_artifact(job, "instruction", instruction_digest, artifacts)?;
            }
            if let Some(prompt_digest) = descriptor.prompt_digest() {
                verify_referenced_artifact(job, "prompt", prompt_digest, artifacts)?;
            }
            Ok(())
        }
        ProducerDescriptorLookup::Unavailable(status) => {
            Err(OracleError::ProducerProvenanceMismatch {
                job,
                detail: format!("artifact {digest} unavailable: {status}"),
            })
        }
        ProducerDescriptorLookup::UnsupportedFormatVersion(err) => {
            Err(OracleError::ProducerProvenanceMismatch { job, detail: err.to_string() })
        }
        ProducerDescriptorLookup::InvalidPayload(detail) => {
            Err(OracleError::ProducerProvenanceMismatch { job, detail })
        }
    }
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
#[path = "../tests/unit/oracle.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/oracle.rs"]
mod proptests;
