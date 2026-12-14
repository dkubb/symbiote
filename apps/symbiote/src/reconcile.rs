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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconciledJobList {
    items: Vec<ReconciledJobEntry>,
}

impl ReconciledJobList {
    /// Validate and wrap reconciled job entries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_STATUS_JOBS`.
    pub fn try_new(items: Vec<ReconciledJobEntry>) -> Result<Self, BoundedListError> {
        if items.len() > MAX_STATUS_JOBS {
            return Err(BoundedListError::new(items.len(), MAX_STATUS_JOBS));
        }
        Ok(Self { items })
    }

    /// Borrow the validated [`ReconciledJobEntry`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[ReconciledJobEntry] {
        &self.items
    }
}

impl Deref for ReconciledJobList {
    type Target = [ReconciledJobEntry];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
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
}

const fn is_reconcilable_phase(phase: JobPhase) -> bool {
    matches!(phase, JobPhase::InDoubt | JobPhase::Submitted | JobPhase::Running)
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
        crate::plan_runner::load_persisted_plan_capacity(Path::new(options.state_dir.as_str()));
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
mod tests {
    use core::str::FromStr;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::Context;
    use symbiote_kernel::{CapabilityId, JobId, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };
    use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence, WorkerPort as _};
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::{
        ReconcileResolution, ReconcileWorker, ReconciledJobList, derive_retry_witness_id,
        reconcile_session_jobs,
    };
    use crate::cli::{
        OutputFormat, ReconcileEvidence, ReconcileOptions, ReconcileTarget, StateDirPath,
    };
    use crate::session::AppError;
    use crate::status::{StatusDisposition, inspect_session_status};

    static RECONCILE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    pub(super) struct TempReconcileDir {
        path: PathBuf,
    }

    impl TempReconcileDir {
        pub(super) fn new(label: &str) -> io::Result<Self> {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..64 {
                let seq = RECONCILE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("symbiote-reconcile-{label}-{pid}-{seq}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate temp dir"))
        }

        pub(super) fn state_dir(&self) -> Option<StateDirPath> {
            StateDirPath::try_new(self.path.to_str()?.to_owned()).ok()
        }
    }

    impl Drop for TempReconcileDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    fn snapshot_dir(dir: &Path) -> Option<BTreeMap<String, Vec<u8>>> {
        let mut out = BTreeMap::new();
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = fs::read(entry.path()).ok()?;
            out.insert(name, bytes);
        }
        Some(out)
    }

    pub(super) fn two_parallel_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let t_fork = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t_a = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t_b = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let t_join = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
            vec![PlaceId::const_new::<6>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let p6 = PlaceId::const_new::<6>();
        WorkflowNet::try_new(
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t_fork, t_a, t_b, t_join]).ok()?,
            p1,
            p6,
            Vec::new(),
        )
        .ok()
    }

    #[derive(Default)]
    pub(super) struct ScriptedWorker {
        pub(super) reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
        binding: Option<symbiote_runtime::SessionBinding>,
    }

    impl symbiote_runtime::WorkerPort<String> for ScriptedWorker {
        fn dispatch(
            &mut self,
            _job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            Ok(())
        }

        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.reports.pop_front()
        }

        fn send_cancel(&mut self, _job: JobId) {}

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            self.binding
        }

        fn bind_session(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.binding = Some(binding);
            Ok(())
        }
    }

    fn seed_two_in_doubt_jobs(state_dir: &StateDirPath) -> Option<()> {
        let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
        let store = persistence.open_event_log().ok()?;
        let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
        let wf = two_parallel_workflow()?;
        let tag = GuardTag::const_new::<1>();

        let mut coord = Coordinator::with_context_sink(
            store,
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts,
            context_log,
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::try_new(vec!["root".to_owned()]).ok()?,
                    tag,
                )
                .ok()?,
        );
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["forked".to_owned()],
            expansion: None,
        });
        for _ in 0..6 {
            drop(coord.tick().ok()?);
        }
        drop(coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
        drop(coord.mark_in_doubt(JobId::const_new::<3>()).ok()?);
        Some(())
    }

    mod reconcile_session_jobs {
        use super::*;

        #[test]
        fn reconciles_single_job_and_all_jobs_and_rejects_unreconcilable_without_mutation() {
            let checked = (|| -> Option<()> {
                let tmp = TempReconcileDir::new("single-and-all").ok()?;
                let state_dir = tmp.state_dir()?;
                seed_two_in_doubt_jobs(&state_dir)?;
                let j1 = JobId::const_new::<1>();

                assert_eq!(
                    inspect_session_status(&state_dir).ok()?.disposition,
                    StatusDisposition::InDoubt
                );

                // Refusing reconcile on already-succeeded job 1 leaves state_dir byte-for-byte unchanged.
                let before_refusal = snapshot_dir(&tmp.path)?;
                let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
                let bad_job = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(j1),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                });
                assert!(matches!(bad_job, Err(AppError::InvalidConfig { field: "job", .. })));
                assert_eq!(snapshot_dir(&tmp.path)?, before_refusal);

                // Reconcile only job 2: replacement job queued, job 3 still InDoubt.
                let one = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(JobId::const_new::<2>()),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert_eq!(one.reconciled_jobs.len(), 1);
                assert_eq!(one.reconciled_jobs[0].original_job, JobId::const_new::<2>());
                assert_eq!(one.remaining_in_doubt.into_inner(), 1);

                // Reconcile --all clears remaining job 3.
                let rest = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Text,
                })
                .ok()?;
                assert_eq!(rest.reconciled_jobs.len(), 1);
                assert_eq!(rest.reconciled_jobs[0].original_job, JobId::const_new::<3>());
                assert_eq!(rest.remaining_in_doubt.into_inner(), 0);
                assert_eq!(rest.disposition, StatusDisposition::Active);

                // Calling --all again with zero in-doubt jobs fails closed without mutating files.
                let after_all = snapshot_dir(&tmp.path)?;
                assert!(matches!(
                    reconcile_session_jobs(&ReconcileOptions {
                        state_dir,
                        target: ReconcileTarget::All,
                        evidence: ev.clone(),
                        format: OutputFormat::Text,
                    }),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));
                assert_eq!(snapshot_dir(&tmp.path)?, after_all);

                // Witness derivation is deterministic and non-zero; list bounds enforced.
                let w1 = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &ev);
                let w2 = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &ev);
                assert_eq!(w1, w2);
                let dead = ReconcileEvidence::from_str("dead").ok()?;
                let exited = ReconcileEvidence::from_str("process exited").ok()?;
                let w_dead = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &dead);
                let w_exited = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &exited);
                assert_ne!(w_dead, symbiote_kernel::RetryWitnessId::const_new::<1>());
                assert_ne!(w_exited, symbiote_kernel::RetryWitnessId::const_new::<1>());
                assert_ne!(w_dead, w_exited);
                assert!(ReconciledJobList::try_new(Vec::new()).is_ok());
                let mut rw = ReconcileWorker::default();
                assert!(rw.poll_report().is_none());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_requires_matching_witness_kind_and_current_in_doubt_transition() {
            let checked = (|| -> Option<()> {
                let tmp = TempReconcileDir::new("evidence-matching").ok()?;
                let state_dir = tmp.state_dir()?;
                seed_two_in_doubt_jobs(&state_dir)?;
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let session_id = SessionId::const_new::<1>();

                let ev_a = ReconcileEvidence::from_str("operator evidence A").ok()?;
                let ev_b = ReconcileEvidence::from_str("operator evidence B").ok()?;
                let witness_a = derive_retry_witness_id(session_id, j2, &ev_a);
                let witness_b = derive_retry_witness_id(session_id, j2, &ev_b);
                let witness_j3 = derive_retry_witness_id(session_id, j3, &ev_b);

                // Seed stale explicit-policy evidence A and wrong-kind typed-semantics evidence B on j2,
                // plus an earlier-transition evidence B on j3 that later reconciles back to Running.
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (ctx_log, ctxs) = persistence.open_context_log::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                )
                .ok()?;
                let stale_a_id = coord
                    .record_retry_evidence(
                        j2,
                        symbiote_kernel::RetrySafetyEvidence::explicit_policy(witness_a),
                    )
                    .ok()?
                    .id();
                let wrong_kind_id = coord
                    .record_retry_evidence(
                        j2,
                        symbiote_kernel::RetrySafetyEvidence::typed_semantics(witness_b),
                    )
                    .ok()?
                    .id();
                let old_j3_ev_id = coord
                    .record_retry_evidence(
                        j3,
                        symbiote_kernel::RetrySafetyEvidence::explicit_policy(witness_j3),
                    )
                    .ok()?
                    .id();
                coord
                    .worker_mut()
                    .reports
                    .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j3 });
                drop(coord.tick().ok()?);
                assert_eq!(coord.view().job(j3)?.phase, symbiote_kernel::JobPhase::Running);
                drop(coord);

                // Reconciling j2 with evidence B must record fresh explicit_policy(witness_b),
                // ignoring stale_a_id and wrong_kind_id!
                let rec_j2 = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(j2),
                    evidence: ev_b.clone(),
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert_eq!(rec_j2.reconciled_jobs.len(), 1);
                let ReconcileResolution::Retried { evidence_event: used_j2_ev, .. } =
                    rec_j2.reconciled_jobs[0].resolution
                else {
                    return None;
                };
                assert_ne!(used_j2_ev, stale_a_id);
                assert_ne!(used_j2_ev, wrong_kind_id);

                // Reconciling j3 (which returned to Running after old_j3_ev_id) must record fresh
                // evidence linked to the NEW JobInDoubt transition instead of reusing old_j3_ev_id!
                let rec_j3 = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(j3),
                    evidence: ev_b,
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert_eq!(rec_j3.reconciled_jobs.len(), 1);
                let ReconcileResolution::Retried { evidence_event: used_j3_ev, .. } =
                    rec_j3.reconciled_jobs[0].resolution
                else {
                    return None;
                };
                assert_ne!(used_j3_ev, old_j3_ev_id);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_rejects_exhausted_retry_evidence_cap_without_mutating_state_dir() {
            let checked = (|| -> Option<()> {
                let tmp = TempReconcileDir::new("evidence-cap").ok()?;
                let state_dir = tmp.state_dir()?;
                seed_two_in_doubt_jobs(&state_dir)?;
                let j2 = JobId::const_new::<2>();

                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (ctx_log, ctxs) = persistence.open_context_log::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                )
                .ok()?;
                for idx in 1..=u64::try_from(symbiote_kernel::MAX_RETRY_EVIDENCE_PER_JOB).ok()? {
                    let w = symbiote_kernel::RetryWitnessId::try_new(idx).ok()?;
                    drop(
                        coord
                            .record_retry_evidence(
                                j2,
                                symbiote_kernel::RetrySafetyEvidence::typed_semantics(w),
                            )
                            .ok()?,
                    );
                }
                drop(coord);

                let before = snapshot_dir(&tmp.path)?;
                let ev = ReconcileEvidence::from_str("fresh non-matching evidence").ok()?;
                let res = reconcile_session_jobs(&ReconcileOptions {
                    state_dir,
                    target: ReconcileTarget::All,
                    evidence: ev,
                    format: OutputFormat::Json,
                });
                assert!(matches!(
                    res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(
                        symbiote_kernel::KernelError::RetryEvidenceLimitExceeded { job, .. }
                    ))) if job == j2
                ));
                assert_eq!(snapshot_dir(&tmp.path)?, before);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_prechecks_event_log_capacity_before_mutating_state_dir() {
            let checked = (|| -> Option<()> {
                let tmp = TempReconcileDir::new("capacity-precheck").ok()?;
                let state_dir = tmp.state_dir()?;
                seed_two_in_doubt_jobs(&state_dir)?;
                let j2 = JobId::const_new::<2>();
                let current_len =
                    inspect_session_status(&state_dir).ok()?.accepted_events.into_inner();
                let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
                let before = snapshot_dir(&tmp.path)?;

                // 1. Single InDoubt job requires 2 events (evidence + retry): 1 remaining slot must fail unchanged.
                let single_res = super::super::reconcile_session_jobs_with_max_events(
                    &ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target: ReconcileTarget::Job(j2),
                        evidence: ev.clone(),
                        format: OutputFormat::Json,
                    },
                    current_len + 1,
                );
                assert!(matches!(
                    single_res,
                    Err(AppError::Runtime(
                        symbiote_runtime::RuntimeError::EventLogCapacityExceeded
                    ))
                ));
                assert_eq!(snapshot_dir(&tmp.path)?, before);

                // 2. `--all` over 2 InDoubt jobs requires 4 events: 3 remaining slots must fail unchanged.
                let all_res = super::super::reconcile_session_jobs_with_max_events(
                    &ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target: ReconcileTarget::All,
                        evidence: ev.clone(),
                        format: OutputFormat::Json,
                    },
                    current_len + 3,
                );
                assert!(matches!(
                    all_res,
                    Err(AppError::Runtime(
                        symbiote_runtime::RuntimeError::EventLogCapacityExceeded
                    ))
                ));
                assert_eq!(snapshot_dir(&tmp.path)?, before);

                // 3. Exact required headroom (4 remaining slots) succeeds cleanly.
                let exact = super::super::reconcile_session_jobs_with_max_events(
                    &ReconcileOptions {
                        state_dir,
                        target: ReconcileTarget::All,
                        evidence: ev,
                        format: OutputFormat::Json,
                    },
                    current_len + 4,
                )
                .ok()?;
                assert_eq!(exact.reconciled_jobs.len(), 2);
                assert_eq!(exact.remaining_in_doubt.into_inner(), 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_resolves_cancel_requested_in_doubt_and_running_jobs_via_cancelled() {
            let checked = (|| -> Option<()> {
                let tmp = TempReconcileDir::new("cancel-requested").ok()?;
                let state_dir = tmp.state_dir()?;
                seed_two_in_doubt_jobs(&state_dir)?;
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();

                // Leave j2 as (InDoubt, cancel_requested=true) and bring j3 back to (Running, cancel_requested=true).
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (ctx_log, ctxs) = persistence.open_context_log::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                )
                .ok()?;
                coord
                    .worker_mut()
                    .reports
                    .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j2 });
                coord
                    .worker_mut()
                    .reports
                    .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j3 });
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.request_cancel(j2).ok()?);
                drop(coord.mark_in_doubt(j2).ok()?);
                drop(coord.request_cancel(j3).ok()?);
                assert_eq!(coord.view().job(j2)?.phase, symbiote_kernel::JobPhase::InDoubt);
                assert_eq!(coord.view().job(j3)?.phase, symbiote_kernel::JobPhase::Running);
                drop(coord);

                let ev = ReconcileEvidence::from_str("verified cancelled worker exited").ok()?;
                let current_len =
                    inspect_session_status(&state_dir).ok()?.accepted_events.into_inner();
                let before = snapshot_dir(&tmp.path)?;

                // Total needed for --all: j2 needs 1 (JobCancelled), j3 needs 2 (JobInDoubt + JobCancelled) = 3.
                // With only 2 slots left, refused call must leave state_dir byte-for-byte unchanged!
                let tight = super::super::reconcile_session_jobs_with_max_events(
                    &ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target: ReconcileTarget::All,
                        evidence: ev.clone(),
                        format: OutputFormat::Json,
                    },
                    current_len + 2,
                );
                assert!(matches!(
                    tight,
                    Err(AppError::Runtime(
                        symbiote_runtime::RuntimeError::EventLogCapacityExceeded
                    ))
                ));
                assert_eq!(snapshot_dir(&tmp.path)?, before);

                // With full headroom, --all resolves both cancel-requested jobs cleanly to Cancelled!
                let summary = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev,
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert_eq!(summary.reconciled_jobs.len(), 2);
                assert!(matches!(
                    summary.reconciled_jobs[0].resolution,
                    ReconcileResolution::Cancelled { .. }
                ));
                assert!(matches!(
                    summary.reconciled_jobs[1].resolution,
                    ReconcileResolution::Cancelled { .. }
                ));
                assert_eq!(summary.remaining_in_doubt.into_inner(), 0);
                let post = inspect_session_status(&state_dir).ok()?;
                assert_eq!(post.admission_count.into_inner(), 0);
                assert_eq!(
                    post.jobs.iter().find(|j| j.job_id == j2)?.phase,
                    symbiote_kernel::JobPhase::Cancelled
                );
                assert_eq!(
                    post.jobs.iter().find(|j| j.job_id == j3)?.phase,
                    symbiote_kernel::JobPhase::Cancelled
                );

                // Verify both text and JSON formatting render cancelled resolutions cleanly.
                let text = crate::format::format_reconcile_summary(&summary, OutputFormat::Text);
                assert!(text.contains("resolution=cancelled"));
                let json_str =
                    crate::format::format_reconcile_summary(&summary, OutputFormat::Json);
                let parsed: serde_json::Value = serde_json::from_str(&json_str).ok()?;
                assert_eq!(parsed["reconciled_jobs"][0]["resolution"], "cancelled");
                assert!(parsed["reconciled_jobs"][0]["cancelled_event"].is_string());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn refused_reconcile_on_locked_context_log_preserves_torn_event_log_bytes() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                let tmp = TempReconcileDir::new("locked-no-trunc").ok()?;
                let state_dir = tmp.state_dir()?;
                seed_two_in_doubt_jobs(&state_dir)?;

                // Append a torn trailing line to event_log.jsonl and hold an exclusive lock on contexts.jsonl.
                let mut ev_file = fs::OpenOptions::new()
                    .append(true)
                    .open(tmp.path.join("event_log.jsonl"))
                    .ok()?;
                ev_file.write_all(b"{\"kind\":\"accepted\",\"torn_tail").ok()?;
                drop(ev_file);
                let before = snapshot_dir(&tmp.path)?;

                let ctx_lock = fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(tmp.path.join("contexts.jsonl"))
                    .ok()?;
                ctx_lock.try_lock().ok()?;

                let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
                let res = reconcile_session_jobs(&ReconcileOptions {
                    state_dir,
                    target: ReconcileTarget::All,
                    evidence: ev,
                    format: OutputFormat::Json,
                });
                #[cfg(unix)]
                assert!(matches!(
                    res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("exclusive lock")
                ));
                #[cfg(not(unix))]
                assert!(matches!(
                    res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(_)
                    )))
                ));
                drop(ctx_lock.unlock());
                drop(ctx_lock);
                assert_eq!(snapshot_dir(&tmp.path)?, before);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_preflights_event_id_exhaustion_without_partial_writes() {
            use symbiote_event_log::EventId;
            use symbiote_runtime::{
                COORDINATOR_PRODUCER, EnvError, EventLogStore as _, RuntimeError,
            };

            let checked = (|| -> Option<()> {
                let tmp_ev = TempReconcileDir::new("event-id-exhausted").ok()?;
                let state_ev = tmp_ev.state_dir()?;
                seed_two_in_doubt_jobs(&state_ev)?;
                let persistence = SessionPersistence::open(state_ev.as_str()).ok()?;
                let mut store = persistence.open_event_log().ok()?;
                let penultimate = EventId::try_new(1, 9_223_372_036_854_775_806).ok()?;
                store.persist_rejected(penultimate, "pin near sequence limit").ok()?;
                drop(store);

                let before_ev = snapshot_dir(&tmp_ev.path)?;
                let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
                let res_ev = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_ev,
                    target: ReconcileTarget::Job(JobId::const_new::<2>()),
                    evidence: ev,
                    format: OutputFormat::Json,
                });
                assert!(matches!(
                    res_ev,
                    Err(AppError::Runtime(RuntimeError::Env(EnvError::EventSeqExhausted(producer))))
                        if producer == COORDINATOR_PRODUCER
                ));
                assert_eq!(snapshot_dir(&tmp_ev.path)?, before_ev);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_preflights_replacement_job_id_exhaustion_without_partial_writes() {
            use symbiote_kernel::{RevisionId, ScopeInstanceId};
            use symbiote_runtime::{EnvError, RuntimeError};

            let checked = (|| -> Option<()> {
                let tmp_job = TempReconcileDir::new("job-id-exhausted").ok()?;
                let state_job = tmp_job.state_dir()?;
                let p_job = SessionPersistence::open(state_job.as_str()).ok()?;
                let s_job = p_job.open_event_log().ok()?;
                let (ctx_log, ctxs) = p_job.open_context_log::<String>().ok()?;
                let wf = two_parallel_workflow()?;
                let tag = GuardTag::const_new::<1>();
                let j_fork = JobId::const_new::<9_223_372_036_854_775_804>();
                let j_a = JobId::const_new::<9_223_372_036_854_775_805>();
                let j_b = JobId::const_new::<9_223_372_036_854_775_806>();
                let mut coord = Coordinator::with_context_sink(
                    s_job,
                    InMemoryPatternCatalog::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::with_initial_ids(
                        j_fork,
                        ScopeInstanceId::const_new::<2>(),
                        RevisionId::const_new::<2>(),
                    ),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::try_new(vec!["root".to_owned()]).ok()?,
                            tag,
                        )
                        .ok()?,
                );
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                coord
                    .worker_mut()
                    .reports
                    .push_back(symbiote_runtime::WorkerReport::Started { job: j_fork });
                coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                    job: j_fork,
                    outcome: tag,
                    context_delta: vec!["forked".to_owned()],
                    expansion: None,
                });
                for _ in 0..6 {
                    drop(coord.tick().ok()?);
                }
                drop(coord.mark_in_doubt(j_a).ok()?);
                drop(coord.mark_in_doubt(j_b).ok()?);
                drop(coord);

                let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
                let before_all = snapshot_dir(&tmp_job.path)?;
                let res_all = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_job.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                });
                assert!(matches!(
                    res_all,
                    Err(AppError::Runtime(RuntimeError::Env(EnvError::JobIdExhausted)))
                ));
                assert_eq!(snapshot_dir(&tmp_job.path)?, before_all);

                let one = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_job.clone(),
                    target: ReconcileTarget::Job(j_a),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert!(matches!(
                    one.reconciled_jobs[0].resolution,
                    ReconcileResolution::Retried { replacement_job, .. }
                        if replacement_job == JobId::const_new::<9_223_372_036_854_775_807>()
                ));

                let before_last = snapshot_dir(&tmp_job.path)?;
                let res_last = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_job,
                    target: ReconcileTarget::Job(j_b),
                    evidence: ev,
                    format: OutputFormat::Json,
                });
                assert!(matches!(
                    res_last,
                    Err(AppError::Runtime(RuntimeError::Env(EnvError::JobIdExhausted)))
                ));
                assert_eq!(snapshot_dir(&tmp_job.path)?, before_last);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconcile_counts_remaining_orphaned_submitted_and_running_siblings_under_lock() {
            let checked = (|| -> Option<()> {
                let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let tag = GuardTag::const_new::<1>();

                for start_j3_running in [false, true] {
                    let label = if start_j3_running {
                        "remaining-orphaned-running"
                    } else {
                        "remaining-orphaned-submitted"
                    };
                    let tmp = TempReconcileDir::new(label).ok()?;
                    let state_dir = tmp.state_dir()?;
                    let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                    let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
                    let wf = two_parallel_workflow()?;
                    let mut coord = Coordinator::with_context_sink(
                        store,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        ScriptedWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ctxs,
                        ctx_log,
                    );
                    drop(
                        coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::try_new(vec!["root".to_owned()]).ok()?,
                                tag,
                            )
                            .ok()?,
                    );
                    drop(coord.tick().ok()?);
                    drop(coord.tick().ok()?);
                    coord
                        .worker_mut()
                        .reports
                        .push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(
                        symbiote_runtime::WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["forked".to_owned()],
                            expansion: None,
                        },
                    );
                    for _ in 0..6 {
                        drop(coord.tick().ok()?);
                    }
                    if start_j3_running {
                        coord
                            .worker_mut()
                            .reports
                            .push_back(symbiote_runtime::WorkerReport::Started { job: j3 });
                        drop(coord.tick().ok()?);
                    }
                    // Leave j3 orphaned in Submitted/Running (NOT explicitly marked InDoubt).
                    drop(coord);

                    let first = reconcile_session_jobs(&ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target: ReconcileTarget::Job(j2),
                        evidence: ev.clone(),
                        format: OutputFormat::Json,
                    })
                    .ok()?;
                    assert_eq!(first.reconciled_jobs.len(), 1);
                    assert_eq!(first.reconciled_jobs[0].original_job, j2);
                    assert_eq!(first.remaining_in_doubt.into_inner(), 1);
                    assert_eq!(first.disposition, StatusDisposition::InDoubt);

                    let second = reconcile_session_jobs(&ReconcileOptions {
                        state_dir,
                        target: ReconcileTarget::Job(j3),
                        evidence: ev.clone(),
                        format: OutputFormat::Json,
                    })
                    .ok()?;
                    assert_eq!(second.reconciled_jobs.len(), 1);
                    assert_eq!(second.reconciled_jobs[0].original_job, j3);
                    assert_eq!(second.remaining_in_doubt.into_inner(), 0);
                    assert_eq!(second.disposition, StatusDisposition::Active);
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::Context;
    use symbiote_kernel::{CapabilityId, JobId, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence};
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::{ReconcileResolution, is_reconcilable_phase, reconcile_session_jobs};
    use crate::cli::{OutputFormat, ReconcileEvidence, ReconcileOptions, ReconcileTarget};
    use crate::status::{StatusDisposition, inspect_session_status};

    mod reconcile_session_jobs {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(10))]

            #[test]
            fn reconciles_any_evidence_target_and_cancel_state_cleanly(
                evidence_raw in "[a-z][a-z0-9 _-]{0,24}",
                target_kind in 0u8..3,
                cancel_j2 in any::<bool>(),
                mark_j2_in_doubt in any::<bool>(),
                mark_j3_in_doubt in any::<bool>(),
            ) {
                let Ok(evidence) = ReconcileEvidence::from_str(&evidence_raw) else {
                    return Err(TestCaseError::fail("invalid ReconcileEvidence"));
                };
                let Ok(tmp) = super::super::tests::TempReconcileDir::new("prop-reconcile") else {
                    return Err(TestCaseError::fail("failed to create TempReconcileDir"));
                };
                let Some(state_dir) = tmp.state_dir() else {
                    return Err(TestCaseError::fail("failed to build StateDirPath"));
                };
                let Some(wf) = super::super::tests::two_parallel_workflow() else {
                    return Err(TestCaseError::fail("failed to build two_parallel_workflow"));
                };
                let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };
                let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                    return Err(TestCaseError::fail("failed to open session logs"));
                };
                let Ok(init_ctx) = Context::try_new(vec!["root".to_owned()]) else {
                    return Err(TestCaseError::fail("failed to build initial Context"));
                };

                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    super::super::tests::ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(
                    coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok()
                );
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
                coord
                    .worker_mut()
                    .reports
                    .push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(
                    symbiote_runtime::WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["forked".to_owned()],
                        expansion: None,
                    },
                );
                for _ in 0..6 {
                    prop_assert!(coord.tick().is_ok());
                }
                if cancel_j2 {
                    prop_assert!(coord.request_cancel(j2).is_ok());
                }
                if mark_j2_in_doubt {
                    prop_assert!(coord.mark_in_doubt(j2).is_ok());
                }
                if mark_j3_in_doubt {
                    prop_assert!(coord.mark_in_doubt(j3).is_ok());
                }
                drop(coord);

                let target = match target_kind {
                    0 => ReconcileTarget::Job(j2),
                    1 => ReconcileTarget::Job(j3),
                    _ => ReconcileTarget::All,
                };
                let Ok(summary) = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target,
                    evidence,
                    format: OutputFormat::Json,
                }) else {
                    return Err(TestCaseError::fail("reconcile_session_jobs failed"));
                };
                let expected_ids: Vec<JobId> = match target {
                    ReconcileTarget::Job(id) => vec![id],
                    ReconcileTarget::All => vec![j2, j3],
                };
                let expected_remaining_ids: Vec<JobId> = match target {
                    ReconcileTarget::Job(id) if id == j2 => vec![j3],
                    ReconcileTarget::Job(_) => vec![j2],
                    ReconcileTarget::All => Vec::new(),
                };
                let expected_count = expected_ids.len();
                let expected_remaining = expected_remaining_ids.len();
                let expected_disposition = if expected_remaining > 0 {
                    StatusDisposition::InDoubt
                } else {
                    StatusDisposition::Active
                };
                let actual_ids: Vec<JobId> =
                    summary.reconciled_jobs.iter().map(|entry| entry.original_job).collect();
                prop_assert_eq!(actual_ids, expected_ids);
                prop_assert_eq!(summary.reconciled_jobs.len(), expected_count);
                prop_assert_eq!(summary.remaining_in_doubt.into_inner(), expected_remaining);
                prop_assert_eq!(summary.disposition, expected_disposition);
                for entry in summary.reconciled_jobs.as_slice() {
                    if entry.original_job == j2 && cancel_j2 {
                        let is_cancelled = matches!(
                            entry.resolution,
                            ReconcileResolution::Cancelled { .. }
                        );
                        prop_assert!(is_cancelled);
                    } else {
                        let is_retried = matches!(
                            entry.resolution,
                            ReconcileResolution::Retried { .. }
                        );
                        prop_assert!(is_retried);
                    }
                }
                let Ok(post) = inspect_session_status(&state_dir) else {
                    return Err(TestCaseError::fail("post-reconcile inspect_session_status failed"));
                };
                let actual_remaining_ids: Vec<JobId> = post
                    .jobs
                    .iter()
                    .filter(|j| is_reconcilable_phase(j.phase))
                    .map(|j| j.job_id)
                    .collect();
                prop_assert_eq!(actual_remaining_ids, expected_remaining_ids);
                prop_assert_eq!(post.disposition, expected_disposition);
            }
        }
    }
}
