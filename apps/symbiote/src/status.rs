//! Lock-free read-only `Session` inspection for `sym status`.

use core::ops::Deref;
use std::collections::BTreeSet;

use symbiote_context::{Context, ContextStore};
use symbiote_event_log::DEFAULT_MAX_EVENTS;
use symbiote_kernel::{
    CapabilityId, ExecutionState, ExecutionView, Fact, JobId, JobPhase, ScopeInstanceId, SessionId,
};
use symbiote_petri::TransitionId;
use symbiote_runtime::{LogTailHealth, RuntimeError, SessionPersistence};
use symbiote_scheduler::{
    Capacity, CausalFifoRanker, SchedulerPolicy, SessionDisposition, plan_submissions,
};

use crate::cli::StateDirPath;
use crate::plan_runner::BoundedListError;
use crate::session::{
    AppError, EventCount, ScopeRollupList, checked_event_count, derive_final_context,
};

/// Maximum number of [`JobStatusSummary`] entries retained in a [`JobStatusList`].
pub const MAX_STATUS_JOBS: usize = DEFAULT_MAX_EVENTS;

/// Closed seven-state classification of a replayed `Session`'s status.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatusDisposition {
    /// Durable event log contains zero accepted `SessionStarted` facts.
    #[verin(wire = "not_started")]
    NotStarted,
    /// `Session` has admitted live `Job`s, auto-finalizing `CancelObserved` `Job`s, queued `Created` `Job`s, ready transitions, or pending `Splice`s.
    #[verin(wire = "active")]
    Active,
    /// `Session` is stranded on `InDoubt` `Job`s with zero live admitted `Job`s or ready work and requires `sym reconcile`.
    #[verin(wire = "in_doubt")]
    InDoubt,
    /// Root `WorkflowNet` returned exit output with all scopes drained and zero pending work or unmatched guarded `Token`s.
    #[verin(wire = "completed")]
    Completed,
    /// Unmatched guarded `Token`s exist with zero open `Job`s, ready work, or pending `Splice`s.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` halted without reaching root `exit` or holding unmatched guarded `Token`s.
    #[verin(wire = "idle")]
    Idle,
    /// Durable `Session` state is corrupt or missing referenced `Context` records and cannot resume cleanly.
    #[verin(wire = "corrupt")]
    Corrupt,
}

/// Closed two-state classification indicating whether cooperative cancellation was requested on a `Job`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CancelRequestState {
    /// No cooperative cancellation signal has been recorded on this `Job`.
    #[verin(wire = "none")]
    None,
    /// A cooperative cancellation signal is active on this `Job`.
    #[verin(wire = "requested")]
    Requested,
}

impl CancelRequestState {
    /// Convert a boolean cancel flag into [`CancelRequestState`].
    #[inline]
    #[must_use]
    pub(crate) const fn from_requested(requested: bool) -> Self {
        if requested { Self::Requested } else { Self::None }
    }

    /// Return `true` when cancellation was requested.
    #[inline]
    #[must_use]
    pub const fn is_requested(self) -> bool {
        matches!(self, Self::Requested)
    }
}

/// Closed classification of `ContextStore` verification during read-only replay.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContextRecoveryStatus {
    /// `ExecutionState::replay_with_contexts` verified every referenced `ContextId`.
    #[verin(wire = "verified")]
    Verified,
    /// Contexts were unavailable or incomplete; fell back to `ExecutionState::replay`.
    #[verin(wire = "unavailable")]
    Unavailable,
}

/// Closed four-state tail-health classification for `contexts.jsonl` in `sym status`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContextLogTailHealth {
    /// Every byte in the context log belongs to a complete newline-terminated record.
    #[verin(wire = "clean")]
    Clean,
    /// One incomplete unacknowledged trailing line without `\n` is present at EOF.
    #[verin(wire = "torn_trailing_line")]
    TornTrailingLine,
    /// `contexts.jsonl` is absent on disk.
    #[verin(wire = "missing")]
    Missing,
    /// Context log could not be read or parsed, so tail health is unknown.
    #[verin(wire = "unknown")]
    Unknown,
}

impl From<LogTailHealth> for ContextLogTailHealth {
    #[inline]
    fn from(health: LogTailHealth) -> Self {
        match health {
            LogTailHealth::Clean => Self::Clean,
            LogTailHealth::TornTrailingLine => Self::TornTrailingLine,
        }
    }
}

/// Bounded diagnostic text describing a non-fatal read-only context mismatch (`1..=1024` bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=1024))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StatusDiagnostic(String);

/// Per-`Job` observable status summary projected from `ExecutionView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobStatusSummary {
    /// Materialized `JobId`.
    pub job_id: JobId,
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// Materialized atomic `TransitionId`.
    pub transition: TransitionId,
    /// Atomic `CapabilityId` bound to this `Job`.
    pub capability: CapabilityId,
    /// Current lifecycle [`JobPhase`].
    pub phase: JobPhase,
    /// Cooperative cancellation state (`None` or `Requested`).
    pub cancel_state: CancelRequestState,
}

/// Bounded canonical ascending collection of [`JobStatusSummary`] entries (`0..=MAX_STATUS_JOBS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobStatusList {
    items: Vec<JobStatusSummary>,
}

impl JobStatusList {
    /// Validate and wrap per-job status summaries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_STATUS_JOBS`.
    pub fn try_new(items: Vec<JobStatusSummary>) -> Result<Self, BoundedListError> {
        if items.len() > MAX_STATUS_JOBS {
            return Err(BoundedListError::new(items.len(), MAX_STATUS_JOBS));
        }
        Ok(Self { items })
    }

    /// Borrow the validated [`JobStatusSummary`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[JobStatusSummary] {
        &self.items
    }
}

impl Deref for JobStatusList {
    type Target = [JobStatusSummary];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Read-only snapshot summary returned by [`inspect_session_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatusSummary {
    /// Inspected durable `Session` directory path.
    pub state_dir: StateDirPath,
    /// Replayed `SessionId`, or `None` if no `SessionStarted` `Fact` exists yet.
    pub session_id: Option<SessionId>,
    /// Derived [`StatusDisposition`] (`NotStarted`, `Active`, `InDoubt`, `Completed`, `Stuck`, `Idle`, or `Corrupt`).
    pub disposition: StatusDisposition,
    /// Whether `ContextStore` verification succeeded or fell back to `ExecutionState::replay`.
    pub context_status: ContextRecoveryStatus,
    /// Optional diagnostic note when `context_status` is [`ContextRecoveryStatus::Unavailable`].
    pub context_warning: Option<StatusDiagnostic>,
    /// Tail health of `event_log.jsonl` (`Clean` or `TornTrailingLine`).
    pub event_log_tail_health: LogTailHealth,
    /// Tail health of `contexts.jsonl` (`Clean`, `TornTrailingLine`, `Missing`, or `Unknown`).
    pub context_log_tail_health: ContextLogTailHealth,
    /// Total `Accepted` `Fact`s persisted in `event_log.jsonl`.
    pub accepted_events: EventCount,
    /// Total permanently consumed rejected `EventId`s persisted in `event_log.jsonl`.
    pub rejected_events: EventCount,
    /// Count of currently admitted in-flight `Job`s.
    pub admission_count: EventCount,
    /// Bounded hierarchical [`ScopeRollupList`] across every `ScopeInstance`.
    pub scope_rollup: ScopeRollupList,
    /// Bounded per-job status summaries in ascending `JobId` order.
    pub jobs: JobStatusList,
    /// Joined root exit `Context` items when completed and `ContextStore` verification succeeded.
    pub final_context: Option<Context<String>>,
}

fn bound_diagnostic(raw: &str) -> Option<StatusDiagnostic> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let slice = if trimmed.len() > 1024 {
        let cut = trimmed.floor_char_boundary(1024);
        &trimmed[..cut]
    } else {
        trimmed
    };
    StatusDiagnostic::try_new(slice.to_owned()).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterLockState {
    Active,
    Inactive,
}

fn probe_writer_lock_state(path: &std::path::Path) -> WriterLockState {
    match std::fs::File::open(path) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => {
                drop(file.unlock());
                WriterLockState::Inactive
            }
            Err(std::fs::TryLockError::WouldBlock) => WriterLockState::Active,
            Err(std::fs::TryLockError::Error(_)) => WriterLockState::Inactive,
        },
        Err(_) => WriterLockState::Inactive,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapacityProgressState {
    NotStarted,
    CanProgress,
    BlockedByAdmitted,
    Stuck,
    Completed,
    Idle,
}

pub(crate) fn classify_capacity_progress(
    view: ExecutionView<'_>,
    capacity: Capacity,
) -> CapacityProgressState {
    if view.session_id().is_none() {
        return CapacityProgressState::NotStarted;
    }
    let has_ready_work = !view.ready_atomic_transitions().is_empty()
        || !view.ready_composite_entries().is_empty()
        || !view.ready_composite_exits().is_empty()
        || !view.pending_expansions().is_empty();
    if has_ready_work {
        return CapacityProgressState::CanProgress;
    }
    let policy = SchedulerPolicy::new(capacity, CausalFifoRanker);
    match plan_submissions(&view, &policy) {
        SessionDisposition::Selected(_) => CapacityProgressState::CanProgress,
        SessionDisposition::Blocked(_) => CapacityProgressState::BlockedByAdmitted,
        SessionDisposition::Stuck(_) => CapacityProgressState::Stuck,
        SessionDisposition::Waiting => {
            if view.is_root_exited() && view.is_all_scopes_drained() {
                CapacityProgressState::Completed
            } else {
                CapacityProgressState::Idle
            }
        }
    }
}

fn classify_status_disposition(
    view: ExecutionView<'_>,
    jobs: &[JobStatusSummary],
    writer_lock: WriterLockState,
    capacity: Capacity,
    context_status: ContextRecoveryStatus,
) -> StatusDisposition {
    if context_status == ContextRecoveryStatus::Unavailable {
        return StatusDisposition::Corrupt;
    }
    match classify_capacity_progress(view, capacity) {
        CapacityProgressState::NotStarted => StatusDisposition::NotStarted,
        CapacityProgressState::CanProgress => StatusDisposition::Active,
        CapacityProgressState::BlockedByAdmitted => {
            let has_in_doubt = jobs.iter().any(|job| job.phase == JobPhase::InDoubt);
            let has_orphanable_in_flight =
                jobs.iter().any(|job| matches!(job.phase, JobPhase::Submitted | JobPhase::Running));
            let has_cancel_observed = jobs.iter().any(|job| job.phase == JobPhase::CancelObserved);
            let has_resumable_admitted = has_cancel_observed
                || (writer_lock == WriterLockState::Active && has_orphanable_in_flight);
            if (has_in_doubt || has_orphanable_in_flight) && !has_resumable_admitted {
                StatusDisposition::InDoubt
            } else {
                StatusDisposition::Active
            }
        }
        CapacityProgressState::Stuck => StatusDisposition::Stuck,
        CapacityProgressState::Completed => StatusDisposition::Completed,
        CapacityProgressState::Idle => StatusDisposition::Idle,
    }
}

pub(crate) fn classify_offline_status_disposition(
    view: ExecutionView<'_>,
    capacity: Capacity,
) -> Result<(JobStatusList, StatusDisposition), AppError> {
    let jobs = collect_job_summaries(view.event_log().accepted(), view)?;
    let disposition = classify_status_disposition(
        view,
        jobs.as_slice(),
        WriterLockState::Inactive,
        capacity,
        ContextRecoveryStatus::Verified,
    );
    Ok((jobs, disposition))
}

fn collect_job_summaries(
    accepted: &[symbiote_event_log::Accepted<Fact>],
    view: ExecutionView<'_>,
) -> Result<JobStatusList, AppError> {
    let mut job_ids = BTreeSet::new();
    for event in accepted {
        match event.payload() {
            Fact::JobCreated { job, .. } => {
                let _ = job_ids.insert(*job);
            }
            Fact::JobRetried { replacement, .. } => {
                let _ = job_ids.insert(*replacement);
            }
            _ => {}
        }
    }
    let mut jobs = Vec::with_capacity(job_ids.len());
    for job_id in job_ids {
        if let Some(record) = view.job(job_id) {
            jobs.push(JobStatusSummary {
                job_id: record.job_id,
                scope: record.scope,
                transition: record.transition,
                capability: record.capability,
                phase: record.phase,
                cancel_state: CancelRequestState::from_requested(record.cancel_requested),
            });
        }
    }
    JobStatusList::try_new(jobs)
        .map_err(|err| AppError::InvalidConfig { field: "jobs", detail: err.to_string() })
}

enum LoadedContextLog {
    Present(ContextStore<String>, ContextLogTailHealth),
    Missing,
    Unreadable(symbiote_runtime::StoreError),
}

fn load_readonly_context_log(persistence: &SessionPersistence) -> LoadedContextLog {
    let path = persistence.context_log_path();
    if !path.exists() {
        return LoadedContextLog::Missing;
    }
    match persistence.load_readonly_contexts_with_health::<String>() {
        Ok((loaded_contexts, ctx_tail_health)) => {
            LoadedContextLog::Present(loaded_contexts, ContextLogTailHealth::from(ctx_tail_health))
        }
        Err(store_err) => LoadedContextLog::Unreadable(store_err),
    }
}

struct ReplayedStatusContexts {
    state: ExecutionState,
    contexts: ContextStore<String>,
    context_status: ContextRecoveryStatus,
    context_warning: Option<StatusDiagnostic>,
    context_log_tail_health: ContextLogTailHealth,
}

fn replay_with_context_fallback(
    accepted: &[symbiote_event_log::Accepted<Fact>],
    loaded_contexts: ContextStore<String>,
    ctx_tail_health: ContextLogTailHealth,
) -> Result<ReplayedStatusContexts, AppError> {
    match ExecutionState::replay_with_contexts(accepted, &loaded_contexts) {
        Ok(state) => Ok(ReplayedStatusContexts {
            state,
            contexts: loaded_contexts,
            context_status: ContextRecoveryStatus::Verified,
            context_warning: None,
            context_log_tail_health: ctx_tail_health,
        }),
        Err(
            err @ (symbiote_kernel::KernelError::MissingContext(_)
            | symbiote_kernel::KernelError::Context(_)
            | symbiote_kernel::KernelError::JobOutputNotMonotonic { .. }
            | symbiote_kernel::KernelError::CompositeEntryContextMismatch { .. }
            | symbiote_kernel::KernelError::CompositeEntryStillAdmissible { .. }),
        ) => {
            let state = ExecutionState::replay(accepted).map_err(RuntimeError::Kernel)?;
            Ok(ReplayedStatusContexts {
                state,
                contexts: ContextStore::new(),
                context_status: ContextRecoveryStatus::Unavailable,
                context_warning: bound_diagnostic(&format!("context replay mismatch: {err}")),
                context_log_tail_health: ctx_tail_health,
            })
        }
        Err(err) => Err(AppError::Runtime(RuntimeError::Kernel(err))),
    }
}

/// Inspect a durable `Session` directory read-only without acquiring writer locks.
///
/// Replays `ExecutionState::replay_with_contexts` against `event_log.jsonl` and
/// `contexts.jsonl`. When contexts are missing, truncated, or corrupt relative
/// to accepted `Fact`s, falls back to `ExecutionState::replay`, reports
/// [`ContextRecoveryStatus::Unavailable`] alongside a diagnostic note, and
/// classifies the session as [`StatusDisposition::Corrupt`].
///
/// # Errors
///
/// Returns [`AppError`] if `state_dir` does not exist, `event_log.jsonl` is
/// missing or corrupt, or replaying accepted/rejected events fails kernel checks.
pub fn inspect_session_status(state_dir: &StateDirPath) -> Result<SessionStatusSummary, AppError> {
    let persistence =
        SessionPersistence::open_readonly(state_dir.as_str()).map_err(RuntimeError::Store)?;
    let writer_lock = probe_writer_lock_state(&persistence.event_log_path());
    let (snapshot, event_log_tail_health) =
        persistence.load_readonly_event_log_snapshot_with_health().map_err(RuntimeError::Store)?;

    let ReplayedStatusContexts {
        mut state,
        contexts,
        context_status,
        context_warning,
        context_log_tail_health,
    } = match load_readonly_context_log(&persistence) {
        LoadedContextLog::Present(loaded_contexts, ctx_tail_health) => {
            replay_with_context_fallback(&snapshot.accepted, loaded_contexts, ctx_tail_health)?
        }
        LoadedContextLog::Missing => replay_with_context_fallback(
            &snapshot.accepted,
            ContextStore::new(),
            ContextLogTailHealth::Missing,
        )?,
        LoadedContextLog::Unreadable(store_err) => {
            let state = ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
            ReplayedStatusContexts {
                state,
                contexts: ContextStore::new(),
                context_status: ContextRecoveryStatus::Unavailable,
                context_warning: bound_diagnostic(&format!("failed to load contexts: {store_err}")),
                context_log_tail_health: ContextLogTailHealth::Unknown,
            }
        }
    };

    for &rejected_id in &snapshot.rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }

    let view = state.view();
    let jobs = collect_job_summaries(&snapshot.accepted, view)?;
    let capacity =
        crate::plan_runner::load_persisted_plan_capacity(std::path::Path::new(state_dir.as_str()));
    let disposition =
        classify_status_disposition(view, jobs.as_slice(), writer_lock, capacity, context_status);
    let scope_rollup = ScopeRollupList::try_new(view.scope_rollup()).map_err(|err| {
        AppError::InvalidConfig { field: "scope_rollup", detail: err.to_string() }
    })?;
    let final_context = if disposition == StatusDisposition::Completed {
        Some(derive_final_context(&contexts, &view.root_exit_tokens())?)
    } else {
        None
    };

    Ok(SessionStatusSummary {
        state_dir: state_dir.clone(),
        session_id: view.session_id(),
        disposition,
        context_status,
        context_warning,
        event_log_tail_health,
        context_log_tail_health,
        accepted_events: checked_event_count("accepted_events", snapshot.accepted.len())?,
        rejected_events: checked_event_count("rejected_events", snapshot.rejected.len())?,
        admission_count: checked_event_count("admission_count", view.admission_count())?,
        scope_rollup,
        jobs,
        final_context,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::Context;
    #[cfg(unix)]
    use symbiote_kernel::ROOT_SCOPE_ID;
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, JobPhase, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, DispatchedJob, SessionPersistence, TickOutcome, WorkerError,
        WorkerPort, WorkerReport,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::{
        CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, JobStatusList,
        MAX_STATUS_JOBS, StatusDisposition, bound_diagnostic, inspect_session_status,
    };
    use crate::cli::StateDirPath;
    use crate::session::AppError;

    static STATUS_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_STATUS_DIR_ATTEMPTS: usize = 64;

    pub(super) struct TempStatusDir {
        path: PathBuf,
    }

    impl TempStatusDir {
        pub(super) fn new(label: &str) -> io::Result<Self> {
            Self::create_in(
                &std::env::temp_dir(),
                label,
                &STATUS_TEST_COUNTER,
                MAX_STATUS_DIR_ATTEMPTS,
            )
        }

        fn create_in(
            base: &Path,
            label: &str,
            counter: &AtomicU64,
            max_attempts: usize,
        ) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("symbiote-status-test-{label}-{pid}-{seq}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive temp status dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }

        pub(super) fn state_dir(&self) -> Option<StateDirPath> {
            StateDirPath::try_new(self.path.to_str()?.to_owned()).ok()
        }
    }

    impl Drop for TempStatusDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    pub(super) fn one_step_workflow(
        guard: Option<GuardTag>,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let tr = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, guard)],
            vec![p2],
            CapabilityId::const_new::<1001>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
        WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
    }

    pub(super) fn build_two_in_doubt_one_created_session(state_dir: &StateDirPath) -> Option<()> {
        let wf = symbiote_atlas::fan_out_join(
            CapabilityId::const_new::<1000>(),
            vec![
                CapabilityId::const_new::<1001>(),
                CapabilityId::const_new::<1002>(),
                CapabilityId::const_new::<1003>(),
            ],
            CapabilityId::const_new::<1004>(),
        )
        .ok()?;
        let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
        let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
        let mut coord = Coordinator::with_context_sink(
            store,
            InMemoryPatternCatalog::new(),
            ScriptedStatusWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<3>(), CausalFifoRanker),
            ctxs,
            ctx_log,
        );
        let tag = GuardTag::const_new::<1>();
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
        drop(coord.tick().ok()?);
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: vec!["forked".to_owned()],
            expansion: None,
        });
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
        drop(coord.mark_in_doubt(JobId::const_new::<3>()).ok()?);
        assert_eq!(
            coord.view().job(JobId::const_new::<2>()).map(|r| r.phase),
            Some(JobPhase::InDoubt)
        );
        assert_eq!(
            coord.view().job(JobId::const_new::<3>()).map(|r| r.phase),
            Some(JobPhase::InDoubt)
        );
        assert_eq!(
            coord.view().job(JobId::const_new::<4>()).map(|r| r.phase),
            Some(JobPhase::Created)
        );
        drop(coord);
        Some(())
    }

    fn exit_and_guarded_branch_workflow(
        branch_guard: GuardTag,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1001>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, Some(branch_guard))],
            vec![p3],
            CapabilityId::const_new::<1002>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3], vec![t1, t2]).ok()?;
        WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
    }

    pub(super) struct ScriptedStatusWorker {
        pub(super) reports: std::collections::VecDeque<WorkerReport<String>>,
    }

    impl ScriptedStatusWorker {
        pub(super) fn new() -> Self {
            Self { reports: std::collections::VecDeque::new() }
        }
    }

    impl WorkerPort<String> for ScriptedStatusWorker {
        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            self.reports.push_back(WorkerReport::Started { job: job.job_id });
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId) {}

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.reports.pop_front()
        }
    }

    mod domain_types {
        use super::*;

        #[test]
        fn validates_closed_sets_diagnostic_truncation_and_job_list_bounds() {
            assert!(!CancelRequestState::None.is_requested());
            assert!(CancelRequestState::Requested.is_requested());
            assert_eq!(CancelRequestState::from_requested(false), CancelRequestState::None);
            assert_eq!(CancelRequestState::from_requested(true), CancelRequestState::Requested);

            assert_eq!(bound_diagnostic("   "), None);
            let long = "x".repeat(2000);
            let truncated = bound_diagnostic(&long);
            assert_eq!(truncated.as_ref().map(|d| d.as_str().len()), Some(1024));

            assert!(JobStatusList::default().is_empty());
            assert_eq!(JobStatusList::try_new(Vec::new()).map(|l| l.len()), Ok(0));
            let _ = MAX_STATUS_JOBS;
        }
    }

    mod inspect_session_status {
        use super::*;

        #[test]
        fn inspects_live_active_cancelled_and_completed_sessions_without_lock_collision() {
            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("live-lifecycle").ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;

                // Empty event log -> NotStarted (live-writer second-handle read is Unix-only).
                #[cfg(unix)]
                {
                    let empty_status = inspect_session_status(&state_dir).ok()?;
                    assert_eq!(empty_status.session_id, None);
                    assert_eq!(empty_status.disposition, StatusDisposition::NotStarted);
                    assert_eq!(empty_status.jobs.len(), 0);
                }

                // Start session and run job to Running + CancelRequested while locks are held!
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts,
                    context_log,
                );
                let wf = one_step_workflow(None)?;
                let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init_ctx,
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                // Ready atomic transition before CreateJob -> Active.
                #[cfg(unix)]
                {
                    let ready_status = inspect_session_status(&state_dir).ok()?;
                    assert_eq!(ready_status.disposition, StatusDisposition::Active);
                    assert_eq!(ready_status.final_context, None);
                }

                // Tick 1: CreateJob (Selected) -> Active.
                drop(coord.tick().ok()?);
                #[cfg(unix)]
                {
                    let created_status = inspect_session_status(&state_dir).ok()?;
                    assert_eq!(created_status.disposition, StatusDisposition::Active);
                    assert_eq!(created_status.final_context, None);
                }

                // Tick 2: SubmitJob, Tick 3: MarkRunning.
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.request_cancel(JobId::const_new::<1>()).ok()?);

                #[cfg(unix)]
                {
                    let active = inspect_session_status(&state_dir).ok()?;
                    assert_eq!(active.session_id, Some(SessionId::const_new::<1>()));
                    assert_eq!(active.disposition, StatusDisposition::Active);
                    assert_eq!(active.context_status, ContextRecoveryStatus::Verified);
                    assert_eq!(active.admission_count.into_inner(), 1);
                    assert_eq!(active.jobs.len(), 1);
                    assert_eq!(active.jobs[0].job_id, JobId::const_new::<1>());
                    assert_eq!(active.jobs[0].scope, ROOT_SCOPE_ID);
                    assert_eq!(active.jobs[0].phase, JobPhase::Running);
                    assert_eq!(active.jobs[0].cancel_state, CancelRequestState::Requested);
                    assert_eq!(active.final_context, None);
                }

                // Now push success so session completes and verify Completed + final_context!
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["finished".to_owned()],
                    expansion: None,
                });
                drop(coord.tick().ok()?);
                drop(coord);

                let completed = inspect_session_status(&state_dir).ok()?;
                assert_eq!(completed.disposition, StatusDisposition::Completed);
                assert_eq!(completed.admission_count.into_inner(), 0);
                assert_eq!(completed.jobs[0].phase, JobPhase::Succeeded);
                assert_eq!(
                    completed.final_context.as_ref().map(Context::items),
                    Some(&["goal".to_owned(), "finished".to_owned()][..])
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn classifies_stuck_idle_and_context_unavailable_fallback_and_missing_dir() {
            let checked = (|| -> Option<()> {
                // 1. Stuck (unmatched guard token)
                let stuck_tmp = TempStatusDir::new("stuck").ok()?;
                let stuck_dir = stuck_tmp.state_dir()?;
                let p_stuck = SessionPersistence::open(stuck_dir.as_str()).ok()?;
                let s_stuck = p_stuck.open_event_log().ok()?;
                let (stuck_ctx_log, stuck_contexts) = p_stuck.open_context_log::<String>().ok()?;
                let mut coord_stuck = Coordinator::with_context_sink(
                    s_stuck,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    stuck_contexts,
                    stuck_ctx_log,
                );
                let guarded_wf = one_step_workflow(Some(GuardTag::const_new::<2>()))?;
                drop(
                    coord_stuck
                        .start_session(
                            SessionId::const_new::<1>(),
                            guarded_wf,
                            Context::try_new(vec!["g".to_owned()]).ok()?,
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                drop(coord_stuck);
                let stuck_status = inspect_session_status(&stuck_dir).ok()?;
                assert_eq!(stuck_status.disposition, StatusDisposition::Stuck);

                // Remove contexts.jsonl to verify honest Corrupt + Missing reporting.
                fs::remove_file(p_stuck.context_log_path()).ok()?;
                let missing_ctx = inspect_session_status(&stuck_dir).ok()?;
                assert_eq!(missing_ctx.disposition, StatusDisposition::Corrupt);
                assert_eq!(missing_ctx.context_status, ContextRecoveryStatus::Unavailable);
                assert_eq!(missing_ctx.context_log_tail_health, ContextLogTailHealth::Missing);
                assert!(missing_ctx.context_warning.is_some());

                // Corrupt contexts.jsonl followed by a torn trailing line must report Corrupt + Unknown tail health.
                fs::write(p_stuck.context_log_path(), b"not-json\n{\"kind\":\"entry\",\"torn")
                    .ok()?;
                let corrupt_ctx = inspect_session_status(&stuck_dir).ok()?;
                assert_eq!(corrupt_ctx.disposition, StatusDisposition::Corrupt);
                assert_eq!(corrupt_ctx.context_status, ContextRecoveryStatus::Unavailable);
                assert_eq!(corrupt_ctx.context_log_tail_health, ContextLogTailHealth::Unknown);
                assert!(corrupt_ctx.context_warning.is_some());

                // 2. Idle (failed job, zero open jobs, no exit token)
                let idle_tmp = TempStatusDir::new("idle").ok()?;
                let idle_dir = idle_tmp.state_dir()?;
                let p_idle = SessionPersistence::open(idle_dir.as_str()).ok()?;
                let s_idle = p_idle.open_event_log().ok()?;
                let (idle_ctx_log, idle_contexts) = p_idle.open_context_log::<String>().ok()?;
                let mut coord_idle = Coordinator::with_context_sink(
                    s_idle,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    idle_contexts,
                    idle_ctx_log,
                );
                drop(
                    coord_idle
                        .start_session(
                            SessionId::const_new::<1>(),
                            one_step_workflow(None)?,
                            Context::try_new(vec!["g".to_owned()]).ok()?,
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                drop(coord_idle.tick().ok()?);
                drop(coord_idle.tick().ok()?);
                drop(coord_idle.tick().ok()?);
                coord_idle.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::CapabilityError,
                });
                drop(coord_idle.tick().ok()?);
                drop(coord_idle);
                let idle_status = inspect_session_status(&idle_dir).ok()?;
                assert_eq!(idle_status.disposition, StatusDisposition::Idle);
                assert_eq!(idle_status.jobs[0].phase, JobPhase::Failed);

                // 3. Missing directory fails closed.
                let missing =
                    StateDirPath::try_new(idle_tmp.path.join("no-such-dir").to_str()?.to_owned())
                        .ok()?;
                assert!(matches!(inspect_session_status(&missing), Err(AppError::Runtime(_))));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_stuck_without_final_context_when_exit_and_unmatched_guarded_token_coexist() {
            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("exit-plus-unmatched-guard").ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                    context_log,
                );
                let wf = exit_and_guarded_branch_workflow(GuardTag::const_new::<2>())?;
                let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init_ctx,
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );

                // Tick 1: CreateJob, Tick 2: SubmitJob, Tick 3: MarkRunning.
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);

                // Job succeeds with GuardTag(1), emitting both root exit token (p3)
                // and an unmatched guarded branch token (p2 expecting GuardTag(2)).
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["branch-output".to_owned()],
                    expansion: None,
                });
                drop(coord.tick().ok()?);

                // Verify Coordinator::tick() halts as Stuck even though root exited.
                assert!(coord.view().is_root_exited());
                assert!(!coord.view().is_all_scopes_drained());
                assert_eq!(coord.view().unmatched_guarded_tokens().len(), 1);
                let tick_outcome = coord.tick().ok()?;
                assert!(
                    matches!(tick_outcome, TickOutcome::Stuck(ref tokens) if tokens.len() == 1)
                );
                drop(coord);

                // Status inspection must agree with Coordinator::tick() and never extract final_context.
                let status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(status.disposition, StatusDisposition::Stuck);
                assert_eq!(status.context_status, ContextRecoveryStatus::Verified);
                assert_eq!(status.final_context, None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn temp_status_dir_preserves_preexisting_marker_on_collision_and_early_error() {
            let checked = (|| -> Option<()> {
                let sandbox = TempStatusDir::new("collision-sandbox").ok()?;
                let pid = std::process::id();
                let colliding = sandbox.path.join(format!("symbiote-status-test-audit-{pid}-0"));
                let marker = colliding.join("owner");
                fs::create_dir(&colliding).ok()?;
                fs::write(&marker, b"previous owner").ok()?;

                // 1. Early-error startup (exhausted retry budget): Drop is never armed.
                assert!(
                    TempStatusDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1)
                        .is_err()
                );
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                // 2. Normal completion: skips colliding candidate, removes owned dir only.
                let owned =
                    TempStatusDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
                let owned_path = owned.path.clone();
                assert_ne!(owned_path, colliding);
                let state_dir = owned.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                drop(persistence.open_event_log().ok()?);
                assert!(inspect_session_status(&state_dir).is_ok());
                drop(owned);
                assert!(!owned_path.exists());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                // 3. Early-error exit after exclusive creation (missing event log fails status):
                let owned_err =
                    TempStatusDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
                let err_path = owned_err.path.clone();
                let err_state = owned_err.state_dir()?;
                assert!(inspect_session_status(&err_state).is_err());
                drop(owned_err);
                assert!(!err_path.exists());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_in_doubt_disposition_and_torn_trailing_line_health() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("in-doubt-and-torn").ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
                let wf = one_step_workflow(None)?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                    context_log,
                );
                let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
                drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
                // Materialize + submit job 1, then drop without completing and mark InDoubt.
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.mark_in_doubt(JobId::const_new::<1>()).ok()?);
                drop(coord);

                // Status must classify the stranded InDoubt session as StatusDisposition::InDoubt (BUG-015).
                let in_doubt = inspect_session_status(&state_dir).ok()?;
                assert_eq!(in_doubt.disposition, StatusDisposition::InDoubt);
                assert_eq!(in_doubt.event_log_tail_health, super::super::LogTailHealth::Clean);
                assert_eq!(in_doubt.context_log_tail_health, ContextLogTailHealth::Clean);

                // Appending an incomplete trailing line to event_log.jsonl and contexts.jsonl surfaces TornTrailingLine.
                let mut ev_file = fs::OpenOptions::new()
                    .append(true)
                    .open(tmp.path.join("event_log.jsonl"))
                    .ok()?;
                ev_file.write_all(b"{\"kind\":\"accepted\",\"torn").ok()?;
                let mut ctx_file = fs::OpenOptions::new()
                    .append(true)
                    .open(tmp.path.join("contexts.jsonl"))
                    .ok()?;
                ctx_file.write_all(b"{\"id\":99,\"torn").ok()?;
                drop((ev_file, ctx_file));

                let torn = inspect_session_status(&state_dir).ok()?;
                assert_eq!(torn.disposition, StatusDisposition::InDoubt);
                assert_eq!(
                    torn.event_log_tail_health,
                    super::super::LogTailHealth::TornTrailingLine
                );
                assert_eq!(torn.context_log_tail_health, ContextLogTailHealth::TornTrailingLine);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_in_doubt_immediately_after_unowned_budget_exit_while_live_writer_stays_active() {
            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("stranded-unowned").ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let store = persistence.open_event_log().ok()?;
                let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
                let wf = one_step_workflow(None)?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                    context_log,
                );
                let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
                drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
                // Create + Submit + MarkRunning so job 1 is Running while writer holds lock.
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);

                // While the coordinator process still holds the writer lock, status is Active
                // on Unix (Windows LockFileEx rejects second-handle reads while exclusively locked).
                #[cfg(unix)]
                {
                    let while_live = inspect_session_status(&state_dir).ok()?;
                    assert_eq!(while_live.jobs[0].phase, JobPhase::Running);
                    assert_eq!(while_live.disposition, StatusDisposition::Active);
                }

                // Dropping the coordinator (simulating --max-ticks / --max-blocked-polls exit)
                // without persisting JobInDoubt must immediately surface StatusDisposition::InDoubt.
                drop(coord);
                let after_exit = inspect_session_status(&state_dir).ok()?;
                assert_eq!(after_exit.jobs[0].phase, JobPhase::Running);
                assert_eq!(after_exit.disposition, StatusDisposition::InDoubt);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_active_for_crashed_cancel_observed_session_and_resumes_to_cancelled() {
            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("cancel-observed-crashed").ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let (store, context_log, contexts) =
                    persistence.open_session_logs::<String>().ok()?;
                let wf = one_step_workflow(None)?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                    context_log,
                );
                let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
                drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.request_cancel(j1).ok()?);
                coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged { job: j1 });
                drop(coord.tick().ok()?);
                assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::CancelObserved));

                // Crash/drop immediately after CancelAcknowledged (writer lock released):
                // status must report Active (auto-resumable), NOT InDoubt.
                drop(coord);
                let after_crash = inspect_session_status(&state_dir).ok()?;
                assert_eq!(after_crash.jobs[0].phase, JobPhase::CancelObserved);
                assert_eq!(after_crash.disposition, StatusDisposition::Active);

                // Resuming directly finalizes CancelObserved -> Cancelled without reconcile.
                let (rec_store, rec_ctx_log, rec_contexts) =
                    persistence.open_session_logs::<String>().ok()?;
                let mut resumed = Coordinator::recover_with_context_sink(
                    rec_store,
                    InMemoryPatternCatalog::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    rec_contexts,
                    rec_ctx_log,
                )
                .ok()?;
                drop(resumed.tick().ok()?);
                assert_eq!(resumed.view().job(j1).map(|r| r.phase), Some(JobPhase::Cancelled));
                drop(resumed);

                let after_resume = inspect_session_status(&state_dir).ok()?;
                assert_eq!(after_resume.jobs[0].phase, JobPhase::Cancelled);
                assert_eq!(after_resume.disposition, StatusDisposition::Idle);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn uses_persisted_plan_capacity_to_distinguish_active_from_in_doubt() {
            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("capacity-aware").ok()?;
                let state_dir = tmp.state_dir()?;
                build_two_in_doubt_one_created_session(&state_dir)?;

                // Without plan_bindings.json, falls back to capacity 1 -> InDoubt.
                assert_eq!(
                    inspect_session_status(&state_dir).ok()?.disposition,
                    StatusDisposition::InDoubt
                );

                // With plan_bindings.json capacity 3 -> 2 InDoubt + 1 Created can still progress -> Active!
                let bindings_path = tmp.path.join("plan_bindings.json");
                fs::write(&bindings_path, r#"{"filter":"runnable","capacity":3,"bindings":[]}"#)
                    .ok()?;
                assert_eq!(
                    inspect_session_status(&state_dir).ok()?.disposition,
                    StatusDisposition::Active
                );

                // With plan_bindings.json capacity 2 -> 2 InDoubt fills capacity -> InDoubt.
                fs::write(&bindings_path, r#"{"filter":"runnable","capacity":2,"bindings":[]}"#)
                    .ok()?;
                assert_eq!(
                    inspect_session_status(&state_dir).ok()?.disposition,
                    StatusDisposition::InDoubt
                );

                // Legacy plan_bindings.json omitting capacity defaults to 1 -> InDoubt.
                fs::write(&bindings_path, r#"{"filter":"runnable","bindings":[]}"#).ok()?;
                assert_eq!(
                    inspect_session_status(&state_dir).ok()?.disposition,
                    StatusDisposition::InDoubt
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_corrupt_never_active_on_deleted_truncated_or_torn_referenced_contexts() {
            let checked = (|| -> Option<()> {
                let tmp = TempStatusDir::new("corrupt-contexts").ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
                let wf = symbiote_atlas::sequence(vec![
                    CapabilityId::const_new::<1001>(),
                    CapabilityId::const_new::<1002>(),
                ])
                .ok()?;
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                let tag = GuardTag::const_new::<1>();
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::try_new(vec!["goal".to_owned()]).ok()?,
                            tag,
                        )
                        .ok()?,
                );
                // Finish step 1 (persisting ContextId 2) and leave step 2 ready -> Active.
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    context_delta: vec!["step-1".to_owned()],
                    expansion: None,
                });
                drop(coord.tick().ok()?);
                drop(coord);

                let ctx_path = persistence.context_log_path();
                let original_ctx = fs::read_to_string(&ctx_path).ok()?;
                let lines: Vec<&str> = original_ctx.lines().collect();
                assert!(lines.len() >= 2);

                // Baseline healthy session is Active with Verified contexts.
                let baseline = inspect_session_status(&state_dir).ok()?;
                assert_eq!(baseline.disposition, StatusDisposition::Active);
                assert_eq!(baseline.context_status, ContextRecoveryStatus::Verified);
                assert_eq!(baseline.context_log_tail_health, ContextLogTailHealth::Clean);

                // (a) Truncated contexts.jsonl dropping the last referenced line -> Corrupt (never Active).
                let truncated = format!("{}\n", lines[0]);
                fs::write(&ctx_path, &truncated).ok()?;
                let trunc_status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(trunc_status.disposition, StatusDisposition::Corrupt);
                assert_eq!(trunc_status.context_status, ContextRecoveryStatus::Unavailable);
                assert_eq!(trunc_status.context_log_tail_health, ContextLogTailHealth::Clean);

                // (b) Torn trailing line cutting off referenced ContextId 2 -> Corrupt + TornTrailingLine.
                let torn_cut = format!("{}\n{}", lines[0], &lines[1][..lines[1].len() / 2]);
                fs::write(&ctx_path, &torn_cut).ok()?;
                let torn_status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(torn_status.disposition, StatusDisposition::Corrupt);
                assert_eq!(torn_status.context_status, ContextRecoveryStatus::Unavailable);
                assert_eq!(
                    torn_status.context_log_tail_health,
                    ContextLogTailHealth::TornTrailingLine
                );

                // (c) Deleted contexts.jsonl after accepted events exist -> Corrupt + Missing (never Clean/Active).
                fs::remove_file(&ctx_path).ok()?;
                let deleted_status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(deleted_status.disposition, StatusDisposition::Corrupt);
                assert_eq!(deleted_status.context_status, ContextRecoveryStatus::Unavailable);
                assert_eq!(deleted_status.context_log_tail_health, ContextLogTailHealth::Missing);

                // (d) Unreferenced speculative torn trailing line AFTER all referenced contexts stays Active.
                fs::write(&ctx_path, format!("{original_ctx}{{\"kind\":\"entry\",\"torn")).ok()?;
                let speculative_torn = inspect_session_status(&state_dir).ok()?;
                assert_eq!(speculative_torn.disposition, StatusDisposition::Active);
                assert_eq!(speculative_torn.context_status, ContextRecoveryStatus::Verified);
                assert_eq!(
                    speculative_torn.context_log_tail_health,
                    ContextLogTailHealth::TornTrailingLine
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{
        CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, StatusDisposition,
    };

    mod status_closed_sets {
        use super::*;

        proptest! {
            #[test]
            fn disposition_and_recovery_closed_sets_round_trip(
                disp_idx in 0usize..7,
                cancel_idx in 0usize..2,
                ctx_idx in 0usize..2,
                tail_idx in 0usize..4,
            ) {
                let disp = StatusDisposition::members()[disp_idx];
                prop_assert_eq!(StatusDisposition::parse(disp.as_str()), Ok(disp));
                let cancel = CancelRequestState::members()[cancel_idx];
                prop_assert_eq!(CancelRequestState::parse(cancel.as_str()), Ok(cancel));
                let ctx = ContextRecoveryStatus::members()[ctx_idx];
                prop_assert_eq!(ContextRecoveryStatus::parse(ctx.as_str()), Ok(ctx));
                let tail = ContextLogTailHealth::members()[tail_idx];
                prop_assert_eq!(ContextLogTailHealth::parse(tail.as_str()), Ok(tail));
            }
        }
    }

    mod inspect_session_status {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::Context;
        use symbiote_kernel::{FailureKind, JobId, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence, WorkerReport};
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use super::super::inspect_session_status;
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn classifies_live_crashed_and_terminal_sessions_accurately(
                session_raw in 1u64..=16,
                scenario in 0u8..=5,
                drop_writer in any::<bool>(),
                goal_item in "[a-z]{1,8}",
            ) {
                let Ok(session_id) = SessionId::try_new(session_raw) else {
                    return Err(TestCaseError::fail("invalid SessionId"));
                };
                let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-status") else {
                    return Err(TestCaseError::fail("failed to create TempStatusDir"));
                };
                let Some(state_dir) = tmp.state_dir() else {
                    return Err(TestCaseError::fail("failed to construct StateDirPath"));
                };
                let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };
                let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                    return Err(TestCaseError::fail("failed to open session logs"));
                };
                let Ok(init_ctx) = Context::try_new(vec![goal_item.clone()]) else {
                    return Err(TestCaseError::fail("failed to construct initial Context"));
                };
                let guard = if scenario == 5 { Some(GuardTag::const_new::<2>()) } else { None };
                let Some(wf) = super::super::tests::one_step_workflow(guard) else {
                    return Err(TestCaseError::fail("failed to construct one-step workflow"));
                };

                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, GuardTag>::new(),
                    super::super::tests::ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(coord.start_session(session_id, wf, init_ctx, tag).is_ok());

                if scenario != 5 {
                    prop_assert!(coord.tick().is_ok());
                    prop_assert!(coord.tick().is_ok());
                    prop_assert!(coord.tick().is_ok());
                }
                match scenario {
                    1 => prop_assert!(coord.mark_in_doubt(j1).is_ok()),
                    2 => {
                        prop_assert!(coord.request_cancel(j1).is_ok());
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::CancelAcknowledged { job: j1 });
                        prop_assert!(coord.tick().is_ok());
                    }
                    3 => {
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["done".to_owned()],
                            expansion: None,
                        });
                        prop_assert!(coord.tick().is_ok());
                    }
                    4 => {
                        coord.worker_mut().reports.push_back(WorkerReport::Failed {
                            job: j1,
                            reason: FailureKind::CapabilityError,
                        });
                        prop_assert!(coord.tick().is_ok());
                    }
                    _ => {}
                }
                #[cfg(windows)]
                let drop_writer = {
                    let _ = drop_writer;
                    true
                };
                let holder = if drop_writer {
                    drop(coord);
                    None
                } else {
                    Some(coord)
                };

                let Ok(summary) = inspect_session_status(&state_dir) else {
                    return Err(TestCaseError::fail("inspect_session_status failed"));
                };
                let expected = match scenario {
                    0 if drop_writer => StatusDisposition::InDoubt,
                    0 | 2 => StatusDisposition::Active,
                    1 => StatusDisposition::InDoubt,
                    3 => StatusDisposition::Completed,
                    4 => StatusDisposition::Idle,
                    _ => StatusDisposition::Stuck,
                };
                prop_assert_eq!(summary.session_id, Some(session_id));
                prop_assert_eq!(summary.disposition, expected);
                prop_assert_eq!(summary.context_status, ContextRecoveryStatus::Verified);
                if scenario == 3 {
                    prop_assert_eq!(
                        summary.final_context.as_ref().map(Context::items),
                        Some(&[goal_item, "done".to_owned()][..])
                    );
                } else {
                    prop_assert_eq!(summary.final_context, None);
                }
                drop(holder);
            }

            #[test]
            fn classifies_two_in_doubt_plus_one_created_by_persisted_capacity(
                cap in 1usize..=6,
            ) {
                let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-cap-status") else {
                    return Err(TestCaseError::fail("failed to create TempStatusDir"));
                };
                let Some(state_dir) = tmp.state_dir() else {
                    return Err(TestCaseError::fail("failed to construct StateDirPath"));
                };
                if super::super::tests::build_two_in_doubt_one_created_session(&state_dir)
                    .is_none()
                {
                    return Err(TestCaseError::fail("failed to seed session"));
                }
                let json = format!(r#"{{"filter":"runnable","capacity":{cap},"bindings":[]}}"#);
                prop_assert!(
                    std::fs::write(
                        std::path::Path::new(state_dir.as_str()).join("plan_bindings.json"),
                        json,
                    )
                    .is_ok()
                );
                let Ok(summary) = inspect_session_status(&state_dir) else {
                    return Err(TestCaseError::fail("inspect_session_status failed"));
                };
                let expected = if cap > 2 {
                    StatusDisposition::Active
                } else {
                    StatusDisposition::InDoubt
                };
                prop_assert_eq!(summary.disposition, expected);
            }

            #[test]
            fn never_reports_active_when_context_log_is_missing_or_truncated(
                mode in 0u8..=2,
            ) {
                let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-corrupt-ctx") else {
                    return Err(TestCaseError::fail("failed to create TempStatusDir"));
                };
                let Some(state_dir) = tmp.state_dir() else {
                    return Err(TestCaseError::fail("failed to construct StateDirPath"));
                };
                let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };
                let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                    return Err(TestCaseError::fail("failed to open session logs"));
                };
                let Some(wf) = super::super::tests::one_step_workflow(None) else {
                    return Err(TestCaseError::fail("failed to build workflow"));
                };
                let Ok(init_ctx) = Context::try_new(vec!["goal".to_owned()]) else {
                    return Err(TestCaseError::fail("failed to build context"));
                };
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, GuardTag>::new(),
                    super::super::tests::ScriptedStatusWorker::new(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init_ctx,
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                drop(coord);

                let ctx_path = persistence.context_log_path();
                let Ok(raw) = std::fs::read_to_string(&ctx_path) else {
                    return Err(TestCaseError::fail("failed to read contexts.jsonl"));
                };
                match mode {
                    0 => prop_assert!(std::fs::remove_file(&ctx_path).is_ok()),
                    1 => prop_assert!(std::fs::write(&ctx_path, "").is_ok()),
                    _ => prop_assert!(std::fs::write(&ctx_path, &raw[..raw.len() / 2]).is_ok()),
                }
                let Ok(summary) = inspect_session_status(&state_dir) else {
                    return Err(TestCaseError::fail("inspect_session_status failed"));
                };
                prop_assert_eq!(summary.disposition, StatusDisposition::Corrupt);
                prop_assert_eq!(summary.context_status, ContextRecoveryStatus::Unavailable);
                let expected_tail = match mode {
                    0 => ContextLogTailHealth::Missing,
                    1 => ContextLogTailHealth::Clean,
                    _ => ContextLogTailHealth::TornTrailingLine,
                };
                prop_assert_eq!(summary.context_log_tail_health, expected_tail);
            }
        }
    }
}
