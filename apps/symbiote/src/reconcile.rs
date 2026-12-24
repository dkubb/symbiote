//! Offline operator-attested reconciliation for stranded `InDoubt` `Job`s (`sym reconcile`).
//!
//! Pre-validates the durable state directory strictly read-only before opening
//! writable logs or acquiring exclusive locks, relies on exclusive state-dir
//! locks (proving no active Symbiote coordinator owns the logs) plus operator
//! `--evidence` attestation (attesting no orphaned external subprocess still
//! owns the targeted `Job`s), marks orphaned `Submitted`/`Running` `Job`s
//! `InDoubt` if needed, records explicit-policy [`RetrySafetyEvidence`], and
//! issues [`Coordinator::retry_job`] so the `Session` can resume cleanly.

use core::ops::Deref;
use std::collections::BTreeSet;
use std::path::Path;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_event_log::{Accepted, EventCapacity, EventId};
use symbiote_kernel::{
    ExecutionState, ExecutionView, Fact, JobId, JobPhase, KernelError, MAX_RETRY_EVIDENCE_PER_JOB,
    RetrySafetyEvidence, RetryWitnessId, SessionId,
};
use symbiote_runtime::{
    COORDINATOR_PRODUCER, Coordinator, DeterministicEnv, DispatchedJob, RuntimeEnv as _,
    RuntimeError, SessionBinding, SessionPersistence, WorkerError, WorkerJobOwnership, WorkerPort,
    WorkerReport, WorkerSessionError,
};

use crate::cli::{ReconcileEvidence, ReconcileOptions, ReconcileTarget, StateDirPath};
use crate::plan_runner::BoundedListError;
use crate::provenance::{
    DurableProvenanceIndex, load_provenance_index_readonly, record_reconcile_rationale_provenance,
    store_reconcile_rationale_artifact,
};
use crate::session::{AppError, EventCount, checked_event_count, store_err_to_app};
use crate::status::{MAX_STATUS_JOBS, StatusDisposition, classify_offline_status_disposition};

verin::verus! {
    /// Concrete resolution applied to a reconciled `Job`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ReconcileResolution {
        /// Non-cancelled `Job` superseded by a freshly queued replacement `Job`.
        Retried {
            /// Newly queued replacement `JobId` admitted via `Fact::JobRetried`.
            replacement_job: JobId,
            /// Durable `EventId` of the authorizing `Fact::RetryEvidenceRecorded`.
            evidence_event: EventId,
        },
        /// Cancel-requested `Job` terminated via `Fact::JobCancelled`.
        Cancelled {
            /// Durable `EventId` of the persisted `Fact::JobCancelled`.
            cancelled_event: EventId,
        },
    }

    /// One reconciled `Job` transition emitted by [`reconcile_session_jobs`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ReconciledJobEntry {
        /// Original `InDoubt` (or orphaned `Submitted`/`Running`) `JobId`.
        pub original_job: JobId,
        /// Concrete resolution applied to `original_job` (`Retried` or `Cancelled`).
        pub resolution: ReconcileResolution,
    }

    /// Bounded ascending collection of [`ReconciledJobEntry`] records (`0..=MAX_STATUS_JOBS`).
    #[derive(Debug, PartialEq, Eq)]
    pub struct ReconciledJobList {
        items: Vec<ReconciledJobEntry>,
    }

    #[cfg(verus_keep_ghost)]
    impl View for ReconciledJobList {
        type V = Seq<ReconciledJobEntry>;

        closed spec fn view(&self) -> Seq<ReconciledJobEntry> {
            self.items@
        }
    }

    impl ReconciledJobList {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_STATUS_JOBS
        }

        /// Validate and wrap reconciled job entries.
        ///
        /// # Errors
        ///
        /// Returns [`BoundedListError`] if `items.len() > MAX_STATUS_JOBS`.
        pub fn try_new(items: Vec<ReconciledJobEntry>) -> (out: Result<Self, BoundedListError>)
            ensures
                match out {
                    Ok(valid) => items@.len() <= MAX_STATUS_JOBS && valid@ == items@,
                    Err(err) => {
                        items@.len() > MAX_STATUS_JOBS
                            && err.spec_actual() == items@.len()
                            && err.spec_max() == MAX_STATUS_JOBS
                    }
                },
        {
            if items.len() > MAX_STATUS_JOBS {
                return Err(BoundedListError::new(items.len(), MAX_STATUS_JOBS));
            }
            Ok(Self { items })
        }

        /// Borrow the validated [`ReconciledJobEntry`] slice.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[ReconciledJobEntry])
            ensures
                out@ == self@,
                out@.len() <= MAX_STATUS_JOBS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }
    }
}

impl Clone for ReconciledJobList {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl Default for ReconciledJobList {
    #[inline]
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

impl Deref for ReconciledJobList {
    type Target = [ReconciledJobEntry];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Observable summary returned by [`reconcile_session_jobs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileSummary {
    /// Reconciled durable `Session` state directory.
    pub state_dir: StateDirPath,
    /// Reconciled `SessionId`.
    pub session_id: SessionId,
    /// Operator-supplied reconciliation rationale.
    pub evidence: ReconcileEvidence,
    /// Ordered list of reconciled `Job` replacements admitted to the log.
    pub reconciled_jobs: ReconciledJobList,
    /// Remaining `InDoubt` (or orphaned `Submitted`/`Running`) `Job` count after reconciliation.
    pub remaining_in_doubt: EventCount,
    /// Resulting post-reconciliation [`StatusDisposition`].
    pub disposition: StatusDisposition,
}

/// Offline non-dispatching worker port used during `sym reconcile`.
///
/// Never spawns or adopts live subprocesses, so `job_ownership` honestly reports
/// [`WorkerJobOwnership::Unknown`]; exclusive state-dir file locks guarantee no
/// active Symbiote coordinator owns the logs while operator `--evidence` attests
/// that no orphaned external subprocess still owns the targeted `Job`s.
#[derive(Default)]
struct ReconcileWorker {
    session: symbiote_runtime::WorkerSessionContextSlot<String>,
}

impl WorkerPort<String> for ReconcileWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Err(WorkerError::DispatchRejected(
            "reconcile worker never dispatches live subprocesses".to_owned(),
        ))
    }

    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn next_job_deadline(
        &self,
        _target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_runtime::EpochMillis> {
        None
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn current_epoch_millis(&self) -> Option<symbiote_runtime::EpochMillis> {
        None
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        symbiote_runtime::WorkerRetentionState::Clean
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        symbiote_runtime::verify_worker_session_binding(
            self.session.binding(),
            symbiote_runtime::WorkerRetentionState::Clean,
            expected,
        )
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify_binding_with_state(
            binding,
            symbiote_runtime::WorkerRetentionState::Clean,
        )
    }

    fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(
            expected,
            initial_context,
            symbiote_runtime::WorkerRetentionState::Clean,
        )
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify_with_state(
            binding,
            initial_context,
            symbiote_runtime::WorkerRetentionState::Clean,
        )
    }

    fn restore_job_report_cursor(
        &mut self,
        _job: JobId,
        _cursor: symbiote_runtime::JobReportCursor,
    ) {
    }

    fn deliver_steering_guidance(
        &mut self,
        _job: JobId,
        _guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
    }
}

verin::verus! {
    const fn is_reconcilable_phase(phase: JobPhase) -> (out: bool)
        ensures
            out <==> matches!(phase, JobPhase::InDoubt | JobPhase::Submitted | JobPhase::Running),
    {
        matches!(phase, JobPhase::InDoubt | JobPhase::Submitted | JobPhase::Running)
    }
}

fn collect_all_job_ids(accepted: &[Accepted<Fact>]) -> BTreeSet<JobId> {
    let mut ids = BTreeSet::new();
    for event in accepted {
        match event.payload() {
            Fact::JobCreated { job, .. } => {
                let _ = ids.insert(*job);
            }
            Fact::JobRetried { replacement, .. } => {
                let _ = ids.insert(*replacement);
            }
            _ => {}
        }
    }
    ids
}

fn select_target_jobs(
    view: ExecutionView<'_>,
    target: ReconcileTarget,
) -> Result<Vec<JobId>, AppError> {
    match target {
        ReconcileTarget::Job(job_id) => {
            let Some(record) = view.job(job_id) else {
                return Err(AppError::InvalidConfig {
                    field: "job",
                    detail: format!("job {} does not exist in this session", job_id.as_u64()),
                });
            };
            if !is_reconcilable_phase(record.phase()) {
                return Err(AppError::InvalidConfig {
                    field: "job",
                    detail: format!(
                        "job {} is in phase `{}` and cannot be reconciled (expected in_doubt, submitted, or running)",
                        job_id.as_u64(),
                        record.phase().as_str()
                    ),
                });
            }
            Ok(vec![job_id])
        }
        ReconcileTarget::All => {
            let ids: Vec<JobId> = collect_all_job_ids(view.event_log().accepted())
                .into_iter()
                .filter(|&job_id| {
                    view.job(job_id).is_some_and(|record| is_reconcilable_phase(record.phase()))
                })
                .collect();
            if ids.is_empty() {
                return Err(AppError::InvalidConfig {
                    field: "state_dir",
                    detail: "no in-doubt or orphaned active jobs require reconciliation".to_owned(),
                });
            }
            Ok(ids)
        }
    }
}

pub(crate) fn derive_retry_witness_id(
    session_id: SessionId,
    job_id: JobId,
    evidence: &ReconcileEvidence,
) -> RetryWitnessId {
    // Deterministic 64-bit FNV-1a digest over (session_id, job_id, evidence),
    // masked to 63 bits (1..=i64::MAX) so high-bit hashes never collapse to 1.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in session_id.as_u64().to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for byte in job_id.as_u64().to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for &byte in evidence.as_str().as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    RetryWitnessId::from_masked_u64(hash)
}

fn find_matching_evidence_for_current_in_doubt(
    view: ExecutionView<'_>,
    job_id: JobId,
    expected_safety: RetrySafetyEvidence,
) -> Option<EventId> {
    view.current_retry_evidence(job_id)
        .iter()
        .rev()
        .copied()
        .find(|&event| view.retry_evidence(job_id, event) == Some(&expected_safety))
}

fn validate_retry_evidence_headroom(
    view: ExecutionView<'_>,
    _session_id: SessionId,
    targets: &[JobId],
    evidence: &ReconcileEvidence,
) -> Result<(), AppError> {
    for &job_id in targets {
        let Some(record) = view.job(job_id) else {
            continue;
        };
        if record.is_cancel_requested() {
            continue;
        }
        let witness = derive_retry_witness_id(record.session_id, job_id, evidence);
        let expected_safety = RetrySafetyEvidence::explicit_policy(witness);
        if find_matching_evidence_for_current_in_doubt(view, job_id, expected_safety).is_none()
            && view.retry_evidence_count(job_id).is_some_and(|count| !count.can_record())
        {
            return Err(AppError::Runtime(RuntimeError::Kernel(
                KernelError::RetryEvidenceLimitExceeded {
                    job: job_id,
                    max: MAX_RETRY_EVIDENCE_PER_JOB,
                },
            )));
        }
    }
    Ok(())
}

struct ReconcileResourceBudget {
    events: usize,
    replacement_jobs: usize,
}

fn required_reconcile_resources(
    view: ExecutionView<'_>,
    _session_id: SessionId,
    targets: &[JobId],
    evidence: &ReconcileEvidence,
) -> ReconcileResourceBudget {
    let mut events = 0usize;
    let mut replacement_jobs = 0usize;
    for &job_id in targets {
        let Some(record) = view.job(job_id) else {
            continue;
        };
        if matches!(record.phase(), JobPhase::Submitted | JobPhase::Running) {
            events = events.saturating_add(1);
        }
        if record.is_cancel_requested() {
            events = events.saturating_add(1);
        } else {
            let witness = derive_retry_witness_id(record.session_id, job_id, evidence);
            let expected_safety = RetrySafetyEvidence::explicit_policy(witness);
            if find_matching_evidence_for_current_in_doubt(view, job_id, expected_safety).is_none()
            {
                events = events.saturating_add(1);
            }
            events = events.saturating_add(1);
            replacement_jobs = replacement_jobs.saturating_add(1);
        }
    }
    ReconcileResourceBudget { events, replacement_jobs }
}

fn validate_reconcile_capacity(
    view: ExecutionView<'_>,
    session_id: SessionId,
    targets: &[JobId],
    evidence: &ReconcileEvidence,
    max_events: EventCapacity,
) -> Result<(), AppError> {
    let effective_max = max_events.min(view.event_log().max_events()).as_usize();
    let current = view.event_log().len();
    let budget = required_reconcile_resources(view, session_id, targets, evidence);
    if current.saturating_add(budget.events) > effective_max {
        return Err(AppError::Runtime(RuntimeError::EventLogCapacityExceeded));
    }
    let mut probe_env = DeterministicEnv::new();
    probe_env.advance_past_state(&view);
    for _ in 0..budget.events {
        let _ = probe_env.next_event_id(COORDINATOR_PRODUCER).map_err(RuntimeError::Env)?;
    }
    for _ in 0..budget.replacement_jobs {
        let _ = probe_env.next_job_id().map_err(RuntimeError::Env)?;
    }
    Ok(())
}

fn require_reconcile_session_id(view: ExecutionView<'_>) -> Result<SessionId, AppError> {
    view.session_id().ok_or_else(|| AppError::InvalidConfig {
        field: "state_dir",
        detail: "cannot reconcile unstarted session without SessionStarted fact".to_owned(),
    })
}

fn validate_reconcile_event_snapshot(
    options: &ReconcileOptions,
    snapshot: &symbiote_runtime::EventLogSnapshot,
) -> Result<(ExecutionState, SessionId), AppError> {
    if snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot reconcile empty state directory `{}` with zero persisted events",
                options.state_dir.as_str()
            ),
        });
    }
    let mut state = ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
    crate::plan_runner::restore_rejected_ids(&mut state, &snapshot.rejected)?;
    let session_id = require_reconcile_session_id(state.view())?;
    Ok((state, session_id))
}

fn validate_reconcile_targets_and_capacity(
    view: ExecutionView<'_>,
    session_id: SessionId,
    options: &ReconcileOptions,
    max_events: EventCapacity,
) -> Result<Vec<JobId>, AppError> {
    let targets = select_target_jobs(view, options.target)?;
    validate_retry_evidence_headroom(view, session_id, &targets, &options.evidence)?;
    validate_reconcile_capacity(view, session_id, &targets, &options.evidence, max_events)?;
    Ok(targets)
}

fn validate_reconcile_contexts_and_targets(
    options: &ReconcileOptions,
    state: &ExecutionState,
    session_id: SessionId,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &symbiote_context::ContextStore<String>,
    max_events: EventCapacity,
) -> Result<(), AppError> {
    drop(
        ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
            .map_err(RuntimeError::Kernel)?,
    );
    let state_dir_path = Path::new(options.state_dir.as_str());
    drop(crate::plan_runner::load_persisted_status_plan(state_dir_path)?);
    drop(load_provenance_index_readonly(state_dir_path)?);
    drop(validate_reconcile_targets_and_capacity(state.view(), session_id, options, max_events)?);
    Ok(())
}

fn validate_reconcile_readonly(
    options: &ReconcileOptions,
    max_events: EventCapacity,
) -> Result<(), AppError> {
    let dir = Path::new(options.state_dir.as_str());
    if !dir.is_dir() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot reconcile missing state directory `{}`",
                options.state_dir.as_str()
            ),
        });
    }
    SessionPersistence::open_readonly(dir).map_err(store_err_to_app).and_then(|readonly| {
        if !readonly.event_log_path().is_file() {
            return Err(AppError::InvalidConfig {
                field: "state_dir",
                detail: format!(
                    "cannot reconcile empty state directory `{}` with zero persisted events",
                    options.state_dir.as_str()
                ),
            });
        }
        let validated =
            crate::plan_runner::validate_session_state_readonly(&options.state_dir, readonly)?;
        if validated.snapshot().is_empty() {
            return Err(AppError::InvalidConfig {
                field: "state_dir",
                detail: format!(
                    "cannot reconcile empty state directory `{}` with zero persisted events",
                    options.state_dir.as_str()
                ),
            });
        }
        let view = validated.state().view();
        let session_id = require_reconcile_session_id(view)?;
        validated.require_verified_contexts()?;
        validated
            .persistence()
            .open_readonly_artifact_store()
            .check_directory_health()
            .map_err(RuntimeError::Store)?;
        drop(crate::plan_runner::load_persisted_status_plan(dir)?);
        drop(load_provenance_index_readonly(dir)?);
        drop(validate_reconcile_targets_and_capacity(view, session_id, options, max_events)?);
        Ok(())
    })
}

/// Reconcile targeted `InDoubt` (or orphaned `Submitted`/`Running`) `Job`s in
/// a durable `Session` state directory by recording explicit-policy retry
/// evidence and admitting replacement `Job`s via [`Coordinator::retry_job`].
///
/// Pre-validates read-only before opening any writable file so refused calls
/// leave `state_dir` byte-for-byte unchanged.
///
/// # Errors
///
/// Returns [`AppError`] if `state_dir` is missing, empty, unstarted, corrupt,
/// locked by an active writer, or has no matching reconcilable `Job`s.
pub fn reconcile_session_jobs(options: &ReconcileOptions) -> Result<ReconcileSummary, AppError> {
    reconcile_session_jobs_with_max_events(options, EventCapacity::MAX)
}

struct LockedReconcileError(AppError);

impl From<symbiote_runtime::StoreError> for LockedReconcileError {
    fn from(err: symbiote_runtime::StoreError) -> Self {
        Self(AppError::Runtime(RuntimeError::Store(err)))
    }
}

impl From<AppError> for LockedReconcileError {
    fn from(err: AppError) -> Self {
        Self(err)
    }
}

fn validate_reconcile_snapshot(
    options: &ReconcileOptions,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &symbiote_context::ContextStore<String>,
    max_events: EventCapacity,
) -> Result<(), AppError> {
    let (state, session_id) = validate_reconcile_event_snapshot(options, snapshot)?;
    validate_reconcile_contexts_and_targets(
        options, &state, session_id, snapshot, contexts, max_events,
    )
}

fn extract_replacement_job(job_id: JobId, fact: &Fact) -> Result<JobId, AppError> {
    match fact {
        Fact::JobRetried { replacement, .. } => Ok(*replacement),
        _ => Err(AppError::InvalidConfig {
            field: "job",
            detail: format!("unexpected fact admitted when retrying job {}", job_id.as_u64()),
        }),
    }
}

fn checked_reconciled_job_list(
    items: Vec<ReconciledJobEntry>,
) -> Result<ReconciledJobList, AppError> {
    ReconciledJobList::try_new(items).map_err(|err| AppError::InvalidConfig {
        field: "reconciled_jobs",
        detail: err.to_string(),
    })
}

type ReconcileCoordinator = Coordinator<
    String,
    symbiote_runtime::FileEventLogStore,
    InMemoryPatternCatalog<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>,
    symbiote_runtime::OrderedWorkerPort<ReconcileWorker, String>,
    DeterministicEnv,
    symbiote_scheduler::CausalFifoRanker,
    symbiote_runtime::FileContextLog<String>,
>;

fn reconcile_single_job(
    coord: &mut ReconcileCoordinator,
    canonical_dir: &Path,
    session_id: SessionId,
    job_id: JobId,
    evidence: &ReconcileEvidence,
    rationale_digest: &symbiote_runtime::ArtifactDigest,
) -> Result<ReconciledJobEntry, AppError> {
    let cancel_requested =
        coord.view().job(job_id).is_some_and(symbiote_kernel::JobRecord::is_cancel_requested);
    let mark_res = if coord
        .view()
        .job(job_id)
        .is_some_and(|rec| matches!(rec.phase(), JobPhase::Submitted | JobPhase::Running))
    {
        coord.mark_in_doubt(job_id).map(|_| ()).map_err(AppError::from)
    } else {
        Ok(())
    };
    mark_res.and_then(|()| {
        if cancel_requested {
            coord.resolve_in_doubt_cancelled(job_id).map_err(AppError::from).and_then(|cancelled| {
                record_reconcile_rationale_provenance(canonical_dir, job_id, None, rationale_digest)
                    .map(|()| ReconciledJobEntry {
                        original_job: job_id,
                        resolution: ReconcileResolution::Cancelled {
                            cancelled_event: cancelled.id(),
                        },
                    })
            })
        } else {
            let job_session = coord.view().job(job_id).map_or(session_id, |rec| rec.session_id);
            let witness = derive_retry_witness_id(job_session, job_id, evidence);
            let expected_safety = RetrySafetyEvidence::explicit_policy(witness);
            let evidence_res = if let Some(existing_id) =
                find_matching_evidence_for_current_in_doubt(coord.view(), job_id, expected_safety)
            {
                Ok(existing_id)
            } else {
                coord
                    .record_retry_evidence(job_id, expected_safety)
                    .map(|ev| ev.id())
                    .map_err(AppError::from)
            };
            evidence_res.and_then(|evidence_event| {
                coord.retry_job(job_id, evidence_event).map_err(AppError::from).and_then(
                    |retried| {
                        record_reconcile_rationale_provenance(
                            canonical_dir,
                            job_id,
                            Some(witness),
                            rationale_digest,
                        )
                        .and_then(|()| extract_replacement_job(job_id, retried.payload()))
                        .map(|replacement_job| ReconciledJobEntry {
                            original_job: job_id,
                            resolution: ReconcileResolution::Retried {
                                replacement_job,
                                evidence_event,
                            },
                        })
                    },
                )
            })
        }
    })
}

fn build_reconcile_summary(
    options: &ReconcileOptions,
    session_id: SessionId,
    coord: &ReconcileCoordinator,
    plan: &crate::plan_runner::PersistedStatusPlan,
    reconciled: Vec<ReconciledJobEntry>,
) -> Result<ReconcileSummary, AppError> {
    classify_offline_status_disposition(coord.view(), plan).and_then(|(post_jobs, disposition)| {
        let remaining_count =
            post_jobs.iter().filter(|job| is_reconcilable_phase(job.phase)).count();
        checked_reconciled_job_list(reconciled).and_then(|reconciled_jobs| {
            checked_event_count("remaining_in_doubt", remaining_count).map(|remaining_in_doubt| {
                ReconcileSummary {
                    state_dir: options.state_dir.clone(),
                    session_id,
                    evidence: options.evidence.clone(),
                    reconciled_jobs,
                    remaining_in_doubt,
                    disposition,
                }
            })
        })
    })
}

fn reconcile_session_jobs_with_max_events(
    options: &ReconcileOptions,
    max_events: EventCapacity,
) -> Result<ReconcileSummary, AppError> {
    validate_reconcile_readonly(options, max_events)?;

    SessionPersistence::open(options.state_dir.as_str()).map_err(store_err_to_app).and_then(
        |persistence| {
            let (store, context_log, contexts) = persistence
                .open_session_logs_with_guard::<String, LockedReconcileError, _>(
                    |snapshot, contexts| {
                        validate_reconcile_snapshot(options, snapshot, contexts, max_events)
                            .map_err(LockedReconcileError)
                    },
                )
                .map_err(|err| err.0)?;
            crate::plan_runner::load_persisted_status_plan(Path::new(options.state_dir.as_str()))
                .and_then(|plan| {
                    Coordinator::recover_with_context_sink(
                        store,
                        InMemoryPatternCatalog::<
                            symbiote_kernel::CapabilityId,
                            symbiote_petri::GuardTag,
                        >::new(),
                        symbiote_runtime::OrderedWorkerPort::new(ReconcileWorker::default()),
                        DeterministicEnv::new(),
                        plan.scheduler_policy(),
                        contexts,
                        context_log,
                    )
                    .map_err(AppError::from)
                    .and_then(|mut coord| {
                        let canonical_dir = coord.store().dir().to_path_buf();
                        require_reconcile_session_id(coord.view()).and_then(|session_id| {
                            validate_reconcile_targets_and_capacity(
                                coord.view(),
                                session_id,
                                options,
                                max_events,
                            )
                            .and_then(|targets| {
                                DurableProvenanceIndex::load(&canonical_dir).and_then(|_| {
                                    persistence
                                        .open_artifact_store()
                                        .map_err(store_err_to_app)
                                        .and_then(|mut artifact_store| {
                                            store_reconcile_rationale_artifact(
                                                &mut artifact_store,
                                                &options.evidence,
                                            )
                                        })
                                        .and_then(|rationale_digest| {
                                            targets
                                                .into_iter()
                                                .try_fold(Vec::new(), |mut acc, job_id| {
                                                    reconcile_single_job(
                                                        &mut coord,
                                                        &canonical_dir,
                                                        session_id,
                                                        job_id,
                                                        &options.evidence,
                                                        &rationale_digest,
                                                    )
                                                    .map(|entry| {
                                                        acc.push(entry);
                                                        acc
                                                    })
                                                })
                                                .and_then(|reconciled| {
                                                    build_reconcile_summary(
                                                        options, session_id, &coord, &plan,
                                                        reconciled,
                                                    )
                                                })
                                        })
                                })
                            })
                        })
                    })
                })
        },
    )
}

#[cfg(test)]
#[path = "../tests/unit/reconcile.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/reconcile.rs"]
mod proptests;
