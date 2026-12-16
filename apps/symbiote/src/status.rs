//! Lock-free read-only `Session` inspection for `sym status`.

use core::ops::Deref;
use std::collections::BTreeSet;

use symbiote_context::{Context, ContextStore};
use symbiote_event_log::DEFAULT_MAX_EVENTS;
use symbiote_kernel::{
    ArtifactDigest, CapabilityId, ExecutionState, ExecutionView, Fact, JobId, JobPhase,
    ScopeInstanceId, SessionId,
};
use symbiote_petri::TransitionId;
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore, FileArtifactStore, LogTailHealth,
    ProducerDescriptor, ProducerDescriptorLookup, RuntimeError, SessionPersistence,
};
use symbiote_scheduler::{
    Capacity, CausalFifoRanker, SchedulerPolicy, SessionDisposition, plan_submissions,
};

use crate::cli::StateDirPath;
use crate::plan_runner::{BoundedList, BoundedListError, PersistedStatusPlan};
use crate::session::{
    AppError, EventCount, ScopeRollupList, checked_event_count, derive_final_context,
};

verin::verus! {
    /// Maximum number of [`JobStatusSummary`] entries retained in a [`JobStatusList`]
    /// (matches [`DEFAULT_MAX_EVENTS`]).
    pub const MAX_STATUS_JOBS: usize = 65_536;
}

const _: () =
    assert!(MAX_STATUS_JOBS == DEFAULT_MAX_EVENTS, "MAX_STATUS_JOBS must match DEFAULT_MAX_EVENTS");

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
    /// Durable `Session` state is corrupt or missing referenced `Context` or producer artifact records and cannot resume cleanly.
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

verin::verus! {
    impl CancelRequestState {
        /// Convert a boolean cancel flag into [`CancelRequestState`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_requested(requested: bool) -> (out: Self)
            ensures
                out == Self::Requested <==> requested,
                out == Self::None <==> !requested,
        {
            if requested { Self::Requested } else { Self::None }
        }

        /// Return `true` when cancellation was requested.
        #[inline]
        #[must_use]
        pub const fn is_requested(self) -> (out: bool)
            ensures
                out <==> self == Self::Requested,
        {
            matches!(self, Self::Requested)
        }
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

verin::verus! {
    impl ContextLogTailHealth {
        #[inline]
        #[must_use]
        const fn from_log_tail_health(health: LogTailHealth) -> (out: Self)
            ensures
                health == LogTailHealth::Clean <==> out == Self::Clean,
                health == LogTailHealth::TornTrailingLine <==> out == Self::TornTrailingLine,
                out != Self::Missing && out != Self::Unknown,
        {
            match health {
                LogTailHealth::Clean => Self::Clean,
                LogTailHealth::TornTrailingLine => Self::TornTrailingLine,
            }
        }
    }
}

impl From<LogTailHealth> for ContextLogTailHealth {
    #[inline]
    fn from(health: LogTailHealth) -> Self {
        Self::from_log_tail_health(health)
    }
}

/// Bounded diagnostic text describing a non-fatal read-only context mismatch (`1..=1024` bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=1024))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StatusDiagnostic(String);

/// Read-only resolution state of a `Job`'s content-addressed [`ProducerDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum JobProducerProvenance {
    /// `Fact::JobSubmitted` recorded no `producer_descriptor_id` (legacy or synthetic `Job`).
    Unrecorded,
    /// `producer_descriptor_id` resolved and integrity-verified through `ArtifactStore`.
    Resolved {
        /// Content-addressed [`ArtifactDigest`] persisted on `Fact::JobSubmitted`.
        descriptor_id: ArtifactDigest,
        /// Decoded and integrity-verified [`ProducerDescriptor`].
        descriptor: ProducerDescriptor,
    },
    /// `producer_descriptor_id` could not be resolved cleanly through `ArtifactStore`.
    Unavailable {
        /// Content-addressed [`ArtifactDigest`] persisted on `Fact::JobSubmitted`.
        descriptor_id: ArtifactDigest,
        /// Closed [`ArtifactStatus`] classifying why resolution failed.
        status: ArtifactStatus,
        /// Optional bounded diagnostic detail.
        diagnostic: Option<StatusDiagnostic>,
    },
}

/// Per-`Job` observable status summary projected from `ExecutionView`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
    /// Read-only resolution state of this `Job`'s [`ProducerDescriptor`].
    pub producer: JobProducerProvenance,
}

/// Bounded canonical ascending collection of [`JobStatusSummary`] entries (`0..=MAX_STATUS_JOBS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobStatusList {
    inner: BoundedList<JobStatusSummary, MAX_STATUS_JOBS>,
}

impl JobStatusList {
    /// Validate and wrap per-job status summaries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_STATUS_JOBS`.
    pub fn try_new(items: Vec<JobStatusSummary>) -> Result<Self, BoundedListError> {
        BoundedList::try_new(items).map(|inner| Self { inner })
    }

    /// Borrow the validated [`JobStatusSummary`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[JobStatusSummary] {
        self.inner.as_slice()
    }
}

impl Deref for JobStatusList {
    type Target = [JobStatusSummary];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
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

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
const UNIX_O_NONBLOCK: i32 = 0x0004;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "mips", target_arch = "mips64")
))]
const UNIX_O_NONBLOCK: i32 = 0x0080;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "sparc", target_arch = "sparc64")
))]
const UNIX_O_NONBLOCK: i32 = 0x4000;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "sparc",
        target_arch = "sparc64",
    ))
))]
const UNIX_O_NONBLOCK: i32 = 0x0800;

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android",
    ))
))]
const UNIX_O_NONBLOCK: i32 = 0x0800;

#[derive(Debug)]
pub(crate) enum OpenReadOnlyRegularError {
    NotFound,
    DanglingSymlink(std::io::Error),
    NonRegular,
    Io(std::io::Error),
}

pub(crate) fn open_readonly_nonblocking_verified(
    path: &std::path::Path,
) -> Result<std::fs::File, OpenReadOnlyRegularError> {
    let mut opts = std::fs::OpenOptions::new();
    let _ = opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.custom_flags(UNIX_O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(OpenReadOnlyRegularError::NotFound);
        }
        Err(err) => return Err(OpenReadOnlyRegularError::Io(err)),
    };
    let fmeta = file.metadata().map_err(OpenReadOnlyRegularError::Io)?;
    if !fmeta.is_file() {
        return Err(OpenReadOnlyRegularError::NonRegular);
    }
    Ok(file)
}

pub(crate) fn open_readonly_regular_file(
    path: &std::path::Path,
) -> Result<std::fs::File, OpenReadOnlyRegularError> {
    let lmeta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(OpenReadOnlyRegularError::NotFound);
        }
        Err(err) => return Err(OpenReadOnlyRegularError::Io(err)),
    };
    if lmeta.file_type().is_symlink() {
        let target_meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(OpenReadOnlyRegularError::DanglingSymlink(err));
            }
            Err(err) => return Err(OpenReadOnlyRegularError::Io(err)),
        };
        if !target_meta.is_file() {
            return Err(OpenReadOnlyRegularError::NonRegular);
        }
    } else if !lmeta.is_file() {
        return Err(OpenReadOnlyRegularError::NonRegular);
    }
    open_readonly_nonblocking_verified(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterLockState {
    Active,
    Inactive,
}

fn classify_writer_lock_result(
    file: &std::fs::File,
    lock_result: &Result<(), std::fs::TryLockError>,
) -> WriterLockState {
    match lock_result {
        Ok(()) => {
            drop(file.unlock());
            WriterLockState::Inactive
        }
        Err(std::fs::TryLockError::WouldBlock) => WriterLockState::Active,
        Err(std::fs::TryLockError::Error(_)) => WriterLockState::Inactive,
    }
}

fn probe_writer_lock_state(path: &std::path::Path) -> WriterLockState {
    match open_readonly_regular_file(path) {
        Ok(file) => classify_writer_lock_result(&file, &file.try_lock_shared()),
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
    plan: &PersistedStatusPlan,
    context_status: ContextRecoveryStatus,
) -> StatusDisposition {
    if context_status == ContextRecoveryStatus::Unavailable
        || jobs.iter().any(|job| matches!(job.producer, JobProducerProvenance::Unavailable { .. }))
    {
        return StatusDisposition::Corrupt;
    }
    match classify_capacity_progress(view, plan.capacity()) {
        CapacityProgressState::NotStarted => StatusDisposition::NotStarted,
        CapacityProgressState::CanProgress => StatusDisposition::Active,
        CapacityProgressState::BlockedByAdmitted => {
            let has_in_doubt = jobs.iter().any(|job| job.phase == JobPhase::InDoubt);
            let has_orphanable_in_flight =
                jobs.iter().any(|job| matches!(job.phase, JobPhase::Submitted | JobPhase::Running));
            let has_cancel_observed = jobs.iter().any(|job| job.phase == JobPhase::CancelObserved);
            let has_recoverable_synthetic = jobs.iter().any(|job| {
                job.cancel_state == CancelRequestState::None
                    && matches!(
                        job.phase,
                        JobPhase::InDoubt | JobPhase::Submitted | JobPhase::Running
                    )
                    && plan.is_synthetic_step(job.scope, job.transition, job.capability)
            });
            let has_resumable_admitted = has_cancel_observed
                || has_recoverable_synthetic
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
    plan: &PersistedStatusPlan,
) -> Result<(JobStatusList, StatusDisposition), AppError> {
    let jobs = collect_job_summaries::<FileArtifactStore>(view.event_log().accepted(), view, None)?;
    let disposition = classify_status_disposition(
        view,
        jobs.as_slice(),
        WriterLockState::Inactive,
        plan,
        ContextRecoveryStatus::Verified,
    );
    Ok((jobs, disposition))
}

fn checked_job_status_list(jobs: Vec<JobStatusSummary>) -> Result<JobStatusList, AppError> {
    JobStatusList::try_new(jobs)
        .map_err(|err| AppError::InvalidConfig { field: "jobs", detail: err.to_string() })
}

const fn artifact_status_severity(status: ArtifactStatus) -> u8 {
    match status {
        ArtifactStatus::Available => 0,
        ArtifactStatus::Redacted => 1,
        ArtifactStatus::DurablyMissing => 2,
        ArtifactStatus::TransientlyUnavailable => 3,
        ArtifactStatus::Invalid => 4,
    }
}

fn verify_leaf_artifact<A: ArtifactStore>(
    artifacts: &A,
    digest: &ArtifactDigest,
) -> Option<ArtifactStatus> {
    match artifacts.get(digest) {
        ArtifactLookup::Available(bytes) => {
            if ArtifactDigest::from_bytes(&bytes).ok().as_ref() == Some(digest) {
                None
            } else {
                Some(ArtifactStatus::Invalid)
            }
        }
        ArtifactLookup::Unavailable(status) => Some(status),
    }
}

fn verify_descriptor_leaves<A: ArtifactStore>(
    artifacts: &A,
    descriptor_id: &ArtifactDigest,
    descriptor: &ProducerDescriptor,
) -> Option<JobProducerProvenance> {
    let instruction_err = descriptor.instruction_digest().and_then(|leaf| {
        verify_leaf_artifact(artifacts, leaf).map(|status| (leaf.clone(), status))
    });
    let prompt_err = descriptor.prompt_digest().and_then(|leaf| {
        verify_leaf_artifact(artifacts, leaf).map(|status| (leaf.clone(), status))
    });
    match (instruction_err, prompt_err) {
        (None, None) => None,
        (Some((leaf, status)), None) => Some(JobProducerProvenance::Unavailable {
            descriptor_id: descriptor_id.clone(),
            status,
            diagnostic: bound_diagnostic(&format!(
                "producer descriptor {descriptor_id} instruction artifact {leaf} is {status}"
            )),
        }),
        (None, Some((leaf, status))) => Some(JobProducerProvenance::Unavailable {
            descriptor_id: descriptor_id.clone(),
            status,
            diagnostic: bound_diagnostic(&format!(
                "producer descriptor {descriptor_id} prompt artifact {leaf} is {status}"
            )),
        }),
        (Some((instr_leaf, instr_status)), Some((prompt_leaf, prompt_status))) => {
            let status = if artifact_status_severity(prompt_status)
                > artifact_status_severity(instr_status)
            {
                prompt_status
            } else {
                instr_status
            };
            Some(JobProducerProvenance::Unavailable {
                descriptor_id: descriptor_id.clone(),
                status,
                diagnostic: bound_diagnostic(&format!(
                    "producer descriptor {descriptor_id} instruction artifact {instr_leaf} is {instr_status} and prompt artifact {prompt_leaf} is {prompt_status}"
                )),
            })
        }
    }
}

fn resolve_job_producer<A: ArtifactStore>(
    artifacts: Option<&A>,
    descriptor_id: Option<&ArtifactDigest>,
) -> Result<JobProducerProvenance, AppError> {
    let Some(digest) = descriptor_id else {
        return Ok(JobProducerProvenance::Unrecorded);
    };
    let Some(store) = artifacts else {
        return Ok(JobProducerProvenance::Unrecorded);
    };
    match ProducerDescriptor::load_from(store, digest) {
        ProducerDescriptorLookup::Available(descriptor) => {
            if let Some(unavailable) = verify_descriptor_leaves(store, digest, &descriptor) {
                return Ok(unavailable);
            }
            Ok(JobProducerProvenance::Resolved { descriptor_id: digest.clone(), descriptor })
        }
        ProducerDescriptorLookup::Unavailable(status) => Ok(JobProducerProvenance::Unavailable {
            descriptor_id: digest.clone(),
            status,
            diagnostic: bound_diagnostic(&format!("producer descriptor {digest} is {status}")),
        }),
        ProducerDescriptorLookup::InvalidPayload(detail) => {
            Ok(JobProducerProvenance::Unavailable {
                descriptor_id: digest.clone(),
                status: ArtifactStatus::Invalid,
                diagnostic: bound_diagnostic(&format!(
                    "producer descriptor {digest} is invalid: {detail}"
                )),
            })
        }
        ProducerDescriptorLookup::UnsupportedFormatVersion(err) => {
            Err(AppError::UnsupportedFormatVersion(err))
        }
    }
}

fn collect_job_summaries<A: ArtifactStore>(
    accepted: &[symbiote_event_log::Accepted<Fact>],
    view: ExecutionView<'_>,
    artifacts: Option<&A>,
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
            let producer = resolve_job_producer(artifacts, record.producer_descriptor_id.as_ref())?;
            jobs.push(JobStatusSummary {
                job_id: record.job_id,
                scope: record.scope,
                transition: record.transition,
                capability: record.capability,
                phase: record.phase,
                cancel_state: CancelRequestState::from_requested(record.cancel_requested),
                producer,
            });
        }
    }
    checked_job_status_list(jobs)
}

enum LoadedContextLog {
    Present(ContextStore<String>, ContextLogTailHealth),
    Missing,
    Unreadable(symbiote_runtime::StoreError),
}

fn load_readonly_context_log(
    state_dir: &StateDirPath,
    persistence: &SessionPersistence,
) -> LoadedContextLog {
    let path = persistence.context_log_path();
    match open_readonly_regular_file(&path) {
        Err(OpenReadOnlyRegularError::NotFound) => LoadedContextLog::Missing,
        Err(OpenReadOnlyRegularError::NonRegular) => {
            LoadedContextLog::Unreadable(symbiote_runtime::StoreError::Backend(format!(
                "open context log `{}`: path is not a regular file",
                path.display()
            )))
        }
        Err(OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err)) => {
            LoadedContextLog::Unreadable(symbiote_runtime::StoreError::Backend(format!(
                "open context log `{}`: {err}",
                path.display()
            )))
        }
        Ok(_file) => {
            match symbiote_runtime::FileContextLog::<String>::load_readonly_with_health(
                state_dir.as_str(),
            ) {
                Ok((loaded_contexts, ctx_tail_health)) => LoadedContextLog::Present(
                    loaded_contexts,
                    ContextLogTailHealth::from(ctx_tail_health),
                ),
                Err(store_err) => LoadedContextLog::Unreadable(store_err),
            }
        }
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

fn restore_rejected_ids(
    state: &mut ExecutionState,
    rejected: &[symbiote_event_log::EventId],
) -> Result<(), AppError> {
    for &rejected_id in rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    Ok(())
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
    } = match load_readonly_context_log(state_dir, &persistence) {
        LoadedContextLog::Present(loaded_contexts, ctx_tail_health) => {
            replay_with_context_fallback(&snapshot.accepted, loaded_contexts, ctx_tail_health)?
        }
        LoadedContextLog::Missing => replay_with_context_fallback(
            &snapshot.accepted,
            ContextStore::new(),
            ContextLogTailHealth::Missing,
        )?,
        LoadedContextLog::Unreadable(
            err @ symbiote_runtime::StoreError::UnsupportedFormatVersion(_),
        ) => {
            return Err(AppError::Runtime(RuntimeError::Store(err)));
        }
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

    restore_rejected_ids(&mut state, &snapshot.rejected)?;

    let view = state.view();
    let artifact_store = persistence.open_readonly_artifact_store();
    artifact_store.check_directory_health().map_err(RuntimeError::Store)?;
    let jobs = collect_job_summaries(&snapshot.accepted, view, Some(&artifact_store))?;
    let plan =
        crate::plan_runner::load_persisted_status_plan(std::path::Path::new(state_dir.as_str()))?;
    let disposition =
        classify_status_disposition(view, jobs.as_slice(), writer_lock, &plan, context_status);
    let scope_rollup: ScopeRollupList = crate::session::checked_scope_rollup(view.scope_rollup())?;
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
#[path = "../tests/unit/status.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/status.rs"]
mod proptests;
