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
use symbiote_event_log::{Accepted, DEFAULT_MAX_EVENTS, EventId};
use symbiote_kernel::{
    ExecutionState, ExecutionView, Fact, JobId, JobPhase, KernelError, MAX_RETRY_EVIDENCE_PER_JOB,
    RetrySafetyEvidence, RetryWitnessId, SessionId,
};
use symbiote_runtime::{
    COORDINATOR_PRODUCER, Coordinator, DeterministicEnv, DispatchedJob, FileContextLog,
    RuntimeEnv as _, RuntimeError, SessionBinding, SessionPersistence, WorkerError,
    WorkerJobOwnership, WorkerPort, WorkerReport, WorkerSessionError,
};
use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

use crate::cli::{ReconcileEvidence, ReconcileOptions, ReconcileTarget, StateDirPath};
use crate::plan_runner::BoundedListError;
use crate::session::{AppError, EventCount, checked_event_count};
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
    binding: Option<SessionBinding>,
}

impl WorkerPort<String> for ReconcileWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Err(WorkerError::DispatchRejected(
            "reconcile worker never dispatches live subprocesses".to_owned(),
        ))
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn send_cancel(&mut self, _job: JobId) {}

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.binding
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        if let Some(existing) = self.binding
            && existing != binding
        {
            return Err(WorkerSessionError::AlreadyBound(existing));
        }
        self.binding = Some(binding);
        Ok(())
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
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
            if !is_reconcilable_phase(record.phase) {
                return Err(AppError::InvalidConfig {
                    field: "job",
                    detail: format!(
                        "job {} is in phase `{}` and cannot be reconciled (expected in_doubt, submitted, or running)",
                        job_id.as_u64(),
                        record.phase.as_str()
                    ),
                });
            }
            Ok(vec![job_id])
        }
        ReconcileTarget::All => {
            let ids: Vec<JobId> = collect_all_job_ids(view.event_log().accepted())
                .into_iter()
                .filter(|&job_id| {
                    view.job(job_id).is_some_and(|record| is_reconcilable_phase(record.phase))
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

fn derive_retry_witness_id(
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
    let masked = hash & 0x7fff_ffff_ffff_ffff;
    let raw = if masked == 0 { 1 } else { masked };
    RetryWitnessId::try_new(raw).unwrap_or(RetryWitnessId::const_new::<1>())
}

fn find_matching_evidence_for_current_in_doubt(
    view: ExecutionView<'_>,
    job_id: JobId,
    expected_safety: RetrySafetyEvidence,
) -> Option<EventId> {
    if view.job(job_id)?.phase != JobPhase::InDoubt {
        return None;
    }
    let accepted = view.event_log().accepted();
    let (in_doubt_idx, in_doubt_id) =
        accepted.iter().enumerate().rev().find_map(|(idx, event)| {
            if let Fact::JobInDoubt { job, .. } = event.payload()
                && *job == job_id
            {
                Some((idx, event.id()))
            } else {
                None
            }
        })?;
    accepted.get(in_doubt_idx + 1..)?.iter().rev().find_map(|event| {
        if let Fact::RetryEvidenceRecorded { job, evidence, causes } = event.payload()
            && *job == job_id
            && *evidence == expected_safety
            && causes.contains(&in_doubt_id)
            && view.retry_evidence(job_id, event.id()) == Some(&expected_safety)
        {
            Some(event.id())
        } else {
            None
        }
    })
}

fn count_recorded_retry_evidence(view: ExecutionView<'_>, job_id: JobId) -> usize {
    view.event_log()
        .accepted()
        .iter()
        .filter(|event| {
            matches!(event.payload(), Fact::RetryEvidenceRecorded { job, .. } if *job == job_id)
        })
        .count()
}

fn validate_retry_evidence_headroom(
    view: ExecutionView<'_>,
    session_id: SessionId,
    targets: &[JobId],
    evidence: &ReconcileEvidence,
) -> Result<(), AppError> {
    for &job_id in targets {
        let Some(record) = view.job(job_id) else {
            continue;
        };
        if record.cancel_requested {
            continue;
        }
        let witness = derive_retry_witness_id(session_id, job_id, evidence);
        let expected_safety = RetrySafetyEvidence::explicit_policy(witness);
        if find_matching_evidence_for_current_in_doubt(view, job_id, expected_safety).is_none()
            && count_recorded_retry_evidence(view, job_id) >= MAX_RETRY_EVIDENCE_PER_JOB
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
    session_id: SessionId,
    targets: &[JobId],
    evidence: &ReconcileEvidence,
) -> ReconcileResourceBudget {
    let mut events = 0usize;
    let mut replacement_jobs = 0usize;
    for &job_id in targets {
        let Some(record) = view.job(job_id) else {
            continue;
        };
        if matches!(record.phase, JobPhase::Submitted | JobPhase::Running) {
            events = events.saturating_add(1);
        }
        if record.cancel_requested {
            events = events.saturating_add(1);
        } else {
            let witness = derive_retry_witness_id(session_id, job_id, evidence);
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
    max_events: usize,
) -> Result<(), AppError> {
    let effective_max = max_events.min(view.event_log().max_events());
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

fn validate_reconcile_readonly(
    options: &ReconcileOptions,
    max_events: usize,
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
    let readonly = SessionPersistence::open_readonly(dir).map_err(RuntimeError::Store)?;
    if !readonly.event_log_path().is_file() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot reconcile empty state directory `{}` with zero persisted events",
                options.state_dir.as_str()
            ),
        });
    }
    let snapshot = readonly.load_readonly_event_log_snapshot().map_err(RuntimeError::Store)?;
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
    for &rejected_id in &snapshot.rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    let Some(session_id) = state.view().session_id() else {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: "cannot reconcile unstarted session without SessionStarted fact".to_owned(),
        });
    };
    let contexts = FileContextLog::<String>::load_readonly(dir).map_err(RuntimeError::Store)?;
    drop(
        ExecutionState::replay_with_contexts(&snapshot.accepted, &contexts)
            .map_err(RuntimeError::Kernel)?,
    );
    let targets = select_target_jobs(state.view(), options.target)?;
    validate_retry_evidence_headroom(state.view(), session_id, &targets, &options.evidence)?;
    validate_reconcile_capacity(state.view(), session_id, &targets, &options.evidence, max_events)?;
    let _ = crate::plan_runner::load_persisted_plan_capacity(dir)?;
    Ok(())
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
    reconcile_session_jobs_with_max_events(options, DEFAULT_MAX_EVENTS)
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
    max_events: usize,
) -> Result<(), AppError> {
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
    for &rejected_id in &snapshot.rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    let Some(session_id) = state.view().session_id() else {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: "cannot reconcile unstarted session without SessionStarted fact".to_owned(),
        });
    };
    drop(
        ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
            .map_err(RuntimeError::Kernel)?,
    );
    let targets = select_target_jobs(state.view(), options.target)?;
    validate_retry_evidence_headroom(state.view(), session_id, &targets, &options.evidence)?;
    validate_reconcile_capacity(state.view(), session_id, &targets, &options.evidence, max_events)?;
    let _ =
        crate::plan_runner::load_persisted_plan_capacity(Path::new(options.state_dir.as_str()))?;
    Ok(())
}

fn reconcile_session_jobs_with_max_events(
    options: &ReconcileOptions,
    max_events: usize,
) -> Result<ReconcileSummary, AppError> {
    validate_reconcile_readonly(options, max_events)?;

    let persistence =
        SessionPersistence::open(options.state_dir.as_str()).map_err(RuntimeError::Store)?;
    let (store, context_log, contexts) = persistence
        .open_session_logs_with_guard::<String, LockedReconcileError, _>(|snapshot, contexts| {
            validate_reconcile_snapshot(options, snapshot, contexts, max_events)?;
            Ok(())
        })
        .map_err(|err| err.0)?;
    let capacity =
        crate::plan_runner::load_persisted_plan_capacity(Path::new(options.state_dir.as_str()))?;
    let mut coord = Coordinator::recover_with_context_sink(
        store,
        InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>::new(),
        ReconcileWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts,
        context_log,
    )?;

    let Some(session_id) = coord.view().session_id() else {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: "cannot reconcile unstarted session without SessionStarted fact".to_owned(),
        });
    };
    let targets = select_target_jobs(coord.view(), options.target)?;
    validate_retry_evidence_headroom(coord.view(), session_id, &targets, &options.evidence)?;
    validate_reconcile_capacity(coord.view(), session_id, &targets, &options.evidence, max_events)?;
    let mut reconciled = Vec::with_capacity(targets.len());

    for job_id in targets {
        let cancel_requested = coord.view().job(job_id).is_some_and(|rec| rec.cancel_requested);
        if coord
            .view()
            .job(job_id)
            .is_some_and(|rec| matches!(rec.phase, JobPhase::Submitted | JobPhase::Running))
        {
            drop(coord.mark_in_doubt(job_id)?);
        }
        let resolution = if cancel_requested {
            let cancelled = coord.resolve_in_doubt_cancelled(job_id)?;
            ReconcileResolution::Cancelled { cancelled_event: cancelled.id() }
        } else {
            let witness = derive_retry_witness_id(session_id, job_id, &options.evidence);
            let expected_safety = RetrySafetyEvidence::explicit_policy(witness);
            let evidence_event = if let Some(existing_id) =
                find_matching_evidence_for_current_in_doubt(coord.view(), job_id, expected_safety)
            {
                existing_id
            } else {
                coord.record_retry_evidence(job_id, expected_safety)?.id()
            };
            let retried = coord.retry_job(job_id, evidence_event)?;
            let replacement_job = match retried.payload() {
                Fact::JobRetried { replacement, .. } => *replacement,
                _ => {
                    return Err(AppError::InvalidConfig {
                        field: "job",
                        detail: format!(
                            "unexpected fact admitted when retrying job {}",
                            job_id.as_u64()
                        ),
                    });
                }
            };
            ReconcileResolution::Retried { replacement_job, evidence_event }
        };
        reconciled.push(ReconciledJobEntry { original_job: job_id, resolution });
    }

    let (post_jobs, disposition) = classify_offline_status_disposition(coord.view(), capacity)?;
    let remaining_count = post_jobs.iter().filter(|job| is_reconcilable_phase(job.phase)).count();
    let reconciled_jobs = ReconciledJobList::try_new(reconciled).map_err(|err| {
        AppError::InvalidConfig { field: "reconciled_jobs", detail: err.to_string() }
    })?;
    let remaining_in_doubt = checked_event_count("remaining_in_doubt", remaining_count)?;

    drop(coord);

    Ok(ReconcileSummary {
        state_dir: options.state_dir.clone(),
        session_id,
        evidence: options.evidence.clone(),
        reconciled_jobs,
        remaining_in_doubt,
        disposition,
    })
}

#[cfg(test)]
#[path = "../tests/unit/reconcile.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/reconcile.rs"]
mod proptests;
