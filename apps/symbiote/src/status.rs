//! Lock-free read-only `Session` inspection for `sym status`.

use core::ops::Deref;
use std::collections::BTreeSet;

use symbiote_context::Context;
use symbiote_event_log::EventCapacity;
use symbiote_kernel::{
    ArtifactDigest, CapabilityId, ExecutionView, Fact, JobId, JobPhase, ScopeInstanceId, SessionId,
    SessionRecord,
};
use symbiote_petri::TransitionId;
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore, FileArtifactStore, LogDigestStatus,
    LogTailHealth, ProducerDescriptor, ProducerDescriptorLookup, RuntimeError, SessionPersistence,
};
use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy, SessionDisposition, plan_submissions};

use crate::cli::StateDirPath;
use crate::plan_runner::{
    BoundedList, BoundedListError, PersistedStatusPlan, SessionMutationAction,
};
use crate::provenance::{
    ProvenanceIndex, ReconcileProvenanceList, ReconcileRationaleProvenance,
    WorktreeCommitProvenance, load_provenance_index_readonly_with_health,
    load_reconcile_rationale_artifact, load_worktree_commit_span,
};
use crate::session::{
    AppError, EventCount, ScopeRollupList, checked_event_count, derive_final_context,
};

verin::verus! {
    /// Maximum number of [`JobStatusSummary`] entries retained in a [`JobStatusList`]
    /// (`65_536`), derived from [`EventCapacity::MAX`] (every `Job` requires a
    /// distinct `Fact::JobCreated` event in the causal `EventLog`).
    pub const MAX_STATUS_JOBS: usize = 65_536;

    /// Formal proof that any session with `job_count <= accepted_events <= EventCapacity::MAX`
    /// stays strictly within [`MAX_STATUS_JOBS`].
    proof fn lemma_status_jobs_bounded_by_event_capacity(
        job_count: usize,
        accepted_events: usize,
    )
        requires
            job_count <= accepted_events,
            accepted_events <= MAX_STATUS_JOBS,
        ensures
            job_count <= MAX_STATUS_JOBS,
    {
    }
}

const _: () = assert!(
    MAX_STATUS_JOBS == EventCapacity::MAX.as_usize(),
    "MAX_STATUS_JOBS must match EventCapacity::MAX"
);

/// Closed seven-state classification of a replayed `Session`'s status.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatusDisposition {
    /// Durable event log contains zero accepted `SessionStarted` facts.
    #[verin(wire = "not_started")]
    NotStarted,
    /// The session has work to do or a live writer waiting to retry a task.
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

/// Closed three-state tail-health classification for `event_log.jsonl` in `sym status`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventLogTailHealth {
    /// Every byte in the event log belongs to a complete newline-terminated record.
    #[verin(wire = "clean")]
    Clean,
    /// One incomplete unacknowledged trailing line without `\n` is present at EOF.
    #[verin(wire = "torn_trailing_line")]
    TornTrailingLine,
    /// `event_log.jsonl` is absent on disk in an unstarted state directory.
    #[verin(wire = "missing")]
    Missing,
}

verin::verus! {
    impl EventLogTailHealth {
        #[inline]
        #[must_use]
        const fn from_log_tail_health(health: LogTailHealth) -> (out: Self)
            ensures
                health == LogTailHealth::Clean <==> out == Self::Clean,
                health == LogTailHealth::TornTrailingLine <==> out == Self::TornTrailingLine,
                out != Self::Missing,
        {
            match health {
                LogTailHealth::Clean => Self::Clean,
                LogTailHealth::TornTrailingLine => Self::TornTrailingLine,
            }
        }
    }
}

impl From<LogTailHealth> for EventLogTailHealth {
    #[inline]
    fn from(health: LogTailHealth) -> Self {
        Self::from_log_tail_health(health)
    }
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

/// Closed three-state tail-health classification for `provenance.jsonl` in `sym status`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProvenanceLogTailHealth {
    /// Every byte in the provenance log belongs to a complete newline-terminated record.
    #[verin(wire = "clean")]
    Clean,
    /// One incomplete unacknowledged trailing line without `\n` is present at EOF.
    #[verin(wire = "torn_trailing_line")]
    TornTrailingLine,
    /// `provenance.jsonl` is absent on disk.
    #[verin(wire = "missing")]
    Missing,
}

verin::verus! {
    impl ProvenanceLogTailHealth {
        #[inline]
        #[must_use]
        const fn from_log_tail_health(health: LogTailHealth) -> (out: Self)
            ensures
                health == LogTailHealth::Clean <==> out == Self::Clean,
                health == LogTailHealth::TornTrailingLine <==> out == Self::TornTrailingLine,
                out != Self::Missing,
        {
            match health {
                LogTailHealth::Clean => Self::Clean,
                LogTailHealth::TornTrailingLine => Self::TornTrailingLine,
            }
        }
    }
}

impl From<LogTailHealth> for ProvenanceLogTailHealth {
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
    /// Read-only resolution state of this `Job`'s Git worktree commit span.
    pub worktree_commits: WorktreeCommitProvenance,
    /// Bounded read-only operator reconciliation rationale provenance records for this `Job`.
    pub reconciliations: ReconcileProvenanceList,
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

    /// Construct a [`JobStatusList`] directly from replayed jobs proven to stay
    /// within `EventCapacity::MAX == MAX_STATUS_JOBS` (`65_536`).
    #[inline]
    #[must_use]
    pub(crate) fn from_proven_bounded(items: Vec<JobStatusSummary>) -> Self {
        Self { inner: BoundedList::from_proven_bounded(items) }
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

/// Bounded canonical ascending collection of [`SessionRecord`] entries (`0..=MAX_STATUS_JOBS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRecordList {
    inner: BoundedList<SessionRecord, MAX_STATUS_JOBS>,
}

impl SessionRecordList {
    /// Validate and wrap per-session records.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_STATUS_JOBS`.
    pub fn try_new(items: Vec<SessionRecord>) -> Result<Self, BoundedListError> {
        BoundedList::try_new(items).map(|inner| Self { inner })
    }

    /// Construct a [`SessionRecordList`] directly from replayed sessions proven to stay
    /// within `EventCapacity::MAX == MAX_STATUS_JOBS` (`65_536`).
    #[inline]
    #[must_use]
    pub(crate) fn from_proven_bounded(items: Vec<SessionRecord>) -> Self {
        Self { inner: BoundedList::from_proven_bounded(items) }
    }

    /// Borrow the validated [`SessionRecord`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[SessionRecord] {
        self.inner.as_slice()
    }
}

impl Deref for SessionRecordList {
    type Target = [SessionRecord];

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
    /// Primary replayed `SessionId`, or `None` if no `SessionStarted` `Fact` exists yet.
    pub session_id: Option<SessionId>,
    /// Bounded per-`Session` records in ascending `SessionId` order for multi-session nets.
    pub sessions: SessionRecordList,
    /// Derived [`StatusDisposition`] (`NotStarted`, `Active`, `InDoubt`, `Completed`, `Stuck`, `Idle`, or `Corrupt`).
    pub disposition: StatusDisposition,
    /// Whether `ContextStore` verification succeeded or fell back to `ExecutionState::replay`.
    pub context_status: ContextRecoveryStatus,
    /// Optional diagnostic note when `context_status` is [`ContextRecoveryStatus::Unavailable`].
    pub context_warning: Option<StatusDiagnostic>,
    /// Tail health of `event_log.jsonl` (`Clean`, `TornTrailingLine`, or `Missing`).
    pub event_log_tail_health: EventLogTailHealth,
    /// Line-digest verification status of `event_log.jsonl` (`Verified` or `LegacyUnchecked`).
    pub event_log_digest_status: LogDigestStatus,
    /// Tail health of `contexts.jsonl` (`Clean`, `TornTrailingLine`, `Missing`, or `Unknown`).
    pub context_log_tail_health: ContextLogTailHealth,
    /// Line-digest verification status of `contexts.jsonl` (`Verified` or `LegacyUnchecked`).
    pub context_log_digest_status: LogDigestStatus,
    /// Tail health of `provenance.jsonl` (`Clean`, `TornTrailingLine`, or `Missing`).
    pub provenance_log_tail_health: ProvenanceLogTailHealth,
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

pub(crate) fn bound_diagnostic(raw: &str) -> Option<StatusDiagnostic> {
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

fn open_regular_file_nonblocking_verified(
    path: &std::path::Path,
    writable: bool,
) -> Result<std::fs::File, OpenReadOnlyRegularError> {
    let mut opts = std::fs::OpenOptions::new();
    let _ = opts.read(true);
    if writable {
        let _ = opts.write(true);
    }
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
    file.metadata().map_err(OpenReadOnlyRegularError::Io).and_then(|fmeta| {
        if fmeta.is_file() { Ok(file) } else { Err(OpenReadOnlyRegularError::NonRegular) }
    })
}

#[cfg(test)]
pub(crate) fn open_readonly_nonblocking_verified(
    path: &std::path::Path,
) -> Result<std::fs::File, OpenReadOnlyRegularError> {
    open_regular_file_nonblocking_verified(path, false)
}

fn open_regular_file_with_mode(
    path: &std::path::Path,
    writable: bool,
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
    open_regular_file_nonblocking_verified(path, writable)
}

pub(crate) fn open_readonly_regular_file(
    path: &std::path::Path,
) -> Result<std::fs::File, OpenReadOnlyRegularError> {
    open_regular_file_with_mode(path, false)
}

pub(crate) fn open_readwrite_regular_file(
    path: &std::path::Path,
) -> Result<std::fs::File, OpenReadOnlyRegularError> {
    open_regular_file_with_mode(path, true)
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
    policy: SchedulerPolicy<CausalFifoRanker>,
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
    match plan_submissions(&view, &policy) {
        SessionDisposition::Selected(_) => CapacityProgressState::CanProgress,
        SessionDisposition::Blocked(_) => CapacityProgressState::BlockedByAdmitted,
        SessionDisposition::Stuck(_) => CapacityProgressState::Stuck,
        SessionDisposition::Waiting => {
            if view.is_root_exited() {
                CapacityProgressState::Completed
            } else {
                CapacityProgressState::Idle
            }
        }
    }
}

/// Artifact of `job` that failed to resolve, as its kind and optional diagnostic.
fn unavailable_job_artifact(
    job: &JobStatusSummary,
) -> Option<(&'static str, Option<&StatusDiagnostic>)> {
    if let JobProducerProvenance::Unavailable { diagnostic, .. } = &job.producer {
        return Some(("producer", diagnostic.as_ref()));
    }
    if let WorktreeCommitProvenance::Unavailable { diagnostic, .. } = &job.worktree_commits {
        return Some(("worktree commit", diagnostic.as_ref()));
    }
    job.reconciliations.iter().find_map(|rec| match rec {
        ReconcileRationaleProvenance::Unavailable { diagnostic, .. } => {
            Some(("reconciliation rationale", diagnostic.as_ref()))
        }
        ReconcileRationaleProvenance::Resolved { .. } => None,
    })
}

fn format_unavailable_artifact_detail(
    action: SessionMutationAction,
    job_id: JobId,
    kind: &str,
    diagnostic: Option<&StatusDiagnostic>,
) -> String {
    let reason = diagnostic.map_or("no diagnostic", StatusDiagnostic::as_str);
    format!(
        "cannot {} with an unavailable {kind} artifact for job {}: {reason}",
        action.verb(),
        job_id.as_u64()
    )
}

fn classify_status_disposition(
    view: ExecutionView<'_>,
    jobs: &[JobStatusSummary],
    writer_lock: WriterLockState,
    plan: &PersistedStatusPlan,
    context_status: ContextRecoveryStatus,
) -> StatusDisposition {
    if context_status == ContextRecoveryStatus::Unavailable
        || jobs.iter().any(|job| unavailable_job_artifact(job).is_some())
    {
        return StatusDisposition::Corrupt;
    }
    let capacity = classify_capacity_progress(view, plan.scheduler_policy());
    // Retry timers belong to the writer and leave no event in the log.
    if matches!(
        capacity,
        CapacityProgressState::BlockedByAdmitted
            | CapacityProgressState::Stuck
            | CapacityProgressState::Idle
    ) && writer_lock == WriterLockState::Active
        && jobs.iter().any(|job| job.phase == JobPhase::Failed)
    {
        return StatusDisposition::Active;
    }
    match capacity {
        CapacityProgressState::NotStarted => StatusDisposition::NotStarted,
        CapacityProgressState::CanProgress => StatusDisposition::Active,
        CapacityProgressState::BlockedByAdmitted => {
            let has_in_doubt = jobs.iter().any(|job| job.phase == JobPhase::InDoubt);
            let has_orphanable_in_flight =
                jobs.iter().any(|job| matches!(job.phase, JobPhase::Submitted | JobPhase::Running));
            let has_cancel_observed = jobs.iter().any(|job| job.phase == JobPhase::CancelObserved);
            let has_recoverable_job = jobs.iter().any(|job| {
                job.cancel_state == CancelRequestState::None
                    && matches!(
                        job.phase,
                        JobPhase::InDoubt | JobPhase::Submitted | JobPhase::Running
                    )
                    && crate::plan_runner::can_retry_automatically(
                        view,
                        job.job_id,
                        plan.is_synthetic_step(job.scope, job.transition, job.capability),
                    )
            });
            let has_resumable_admitted = has_cancel_observed
                || has_recoverable_job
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
    collect_job_summaries::<FileArtifactStore>(view.event_log().accepted(), view, None, None).map(
        |jobs| {
            let disposition = classify_status_disposition(
                view,
                jobs.as_slice(),
                WriterLockState::Inactive,
                plan,
                ContextRecoveryStatus::Verified,
            );
            (jobs, disposition)
        },
    )
}

fn checked_reconcile_provenance_list(
    entries: Vec<ReconcileRationaleProvenance>,
) -> Result<ReconcileProvenanceList, AppError> {
    ReconcileProvenanceList::try_new(entries).map_err(|err| AppError::InvalidConfig {
        field: "reconciliations",
        detail: err.to_string(),
    })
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
            if digest.verify_bytes(&bytes) {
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
    provenance: Option<&ProvenanceIndex>,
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
            let worktree_commits =
                match (artifacts, provenance.and_then(|idx| idx.worktree_digest(job_id))) {
                    (Some(store), Some(digest)) => load_worktree_commit_span(store, digest),
                    _ => WorktreeCommitProvenance::Unrecorded,
                };
            let reconciliations = match (artifacts, provenance) {
                (Some(store), Some(index)) => {
                    let raw = index.reconcile_entries(job_id);
                    let mut resolved = Vec::with_capacity(raw.len());
                    for (witness_id, digest) in raw {
                        resolved.push(load_reconcile_rationale_artifact(
                            store,
                            Some(record.session_id),
                            job_id,
                            *witness_id,
                            digest,
                        ));
                    }
                    checked_reconcile_provenance_list(resolved)
                }
                _ => Ok(ReconcileProvenanceList::default()),
            };
            jobs.push(reconciliations.map(|reconciliations| JobStatusSummary {
                job_id: record.job_id,
                scope: record.scope,
                transition: record.transition,
                capability: record.capability,
                phase: record.phase(),
                cancel_state: CancelRequestState::from_requested(record.is_cancel_requested()),
                producer,
                worktree_commits,
                reconciliations,
            }));
        }
    }
    jobs.into_iter().collect::<Result<Vec<_>, _>>().map(JobStatusList::from_proven_bounded)
}

/// Resolve every artifact that the replayed `Job`s reference, read-only.
///
/// Shared by `sym status`, `run-plan --resume`, and `sym reconcile` so all three
/// judge the same artifacts.
fn resolve_job_statuses(
    state_dir: &std::path::Path,
    view: ExecutionView<'_>,
) -> Result<(JobStatusList, ProvenanceLogTailHealth), AppError> {
    let artifact_store = SessionPersistence::open_readonly(state_dir)
        .map_err(RuntimeError::Store)?
        .open_readonly_artifact_store();
    artifact_store.check_directory_health().map_err(RuntimeError::Store)?;
    let (provenance, provenance_tail_health) =
        load_provenance_index_readonly_with_health(state_dir)?;
    let jobs = collect_job_summaries(
        view.event_log().accepted(),
        view,
        Some(&artifact_store),
        Some(&provenance),
    )?;
    Ok((jobs, provenance_tail_health))
}

/// Refuse a `Session` whose `Job` artifacts make `sym status` report
/// [`StatusDisposition::Corrupt`].
///
/// Shared by `run-plan --resume` and `sym reconcile` (both read-only pre-checks
/// and under-lock re-checks). Artifacts are stored before the `Fact` or index
/// entry that references them, so a crash partway through writing them leaves
/// only unreferenced files, which are not judged here.
///
/// # Errors
///
/// Returns [`AppError`] if the artifact directory, the provenance index, or any
/// referenced artifact is missing, unreadable, or damaged.
pub(crate) fn require_intact_job_artifacts(
    action: SessionMutationAction,
    state_dir: &std::path::Path,
    view: ExecutionView<'_>,
) -> Result<(), AppError> {
    let (jobs, _) = resolve_job_statuses(state_dir, view)?;
    let damaged = jobs.iter().find_map(|job| Some((job.job_id, unavailable_job_artifact(job)?)));
    let Some((job_id, (kind, diagnostic))) = damaged else {
        return Ok(());
    };
    Err(AppError::InvalidConfig {
        field: "state_dir",
        detail: format_unavailable_artifact_detail(action, job_id, kind, diagnostic),
    })
}

/// Inspect a durable `Session` directory read-only without acquiring writer locks.
///
/// Shares `crate::plan_runner::validate_session_state_readonly` with
/// `run-plan --resume` and `sym reconcile` so `event_log.jsonl` replay,
/// rejected-`EventId` restoration, and `contexts.jsonl` verification cannot
/// diverge across readers. When contexts are missing, truncated, or corrupt
/// relative to accepted `Fact`s, reports [`ContextRecoveryStatus::Unavailable`]
/// alongside a diagnostic note and classifies the session as
/// [`StatusDisposition::Corrupt`].
///
/// # Errors
///
/// Returns [`AppError`] if `state_dir` does not exist, `event_log.jsonl` is
/// corrupt or missing beside other persisted session state, replaying
/// accepted/rejected events fails kernel checks, or `plan_bindings.json` is
/// invalid, or missing after `SessionStarted`.
pub fn inspect_session_status(state_dir: &StateDirPath) -> Result<SessionStatusSummary, AppError> {
    let persistence =
        SessionPersistence::open_readonly(state_dir.as_str()).map_err(RuntimeError::Store)?;
    let writer_lock = probe_writer_lock_state(&persistence.event_log_path());
    let validated = crate::plan_runner::validate_session_state_readonly(state_dir, persistence)?;
    let view = validated.state().view();
    let (jobs, provenance_log_tail_health) =
        resolve_job_statuses(std::path::Path::new(state_dir.as_str()), view)?;
    let plan =
        crate::plan_runner::load_status_plan(std::path::Path::new(state_dir.as_str()), view)?;
    let context_status = validated.context_status();
    let disposition =
        classify_status_disposition(view, jobs.as_slice(), writer_lock, &plan, context_status);
    let scope_rollup = ScopeRollupList::from_proven_bounded(view.scope_rollup());
    let final_context = match (disposition, validated.verified_contexts()) {
        (StatusDisposition::Completed, Some(contexts)) => {
            derive_final_context(contexts, &view.root_exit_tokens()).map(Some)
        }
        _ => Ok(None),
    };

    final_context.and_then(|final_context| {
        checked_event_count("accepted_events", validated.snapshot().accepted.len()).and_then(
            |accepted_events| {
                checked_event_count("rejected_events", validated.snapshot().rejected.len())
                    .and_then(|rejected_events| {
                        checked_event_count("admission_count", view.admission_count()).map(
                            |admission_count| SessionStatusSummary {
                                state_dir: state_dir.clone(),
                                session_id: view.session_id(),
                                sessions: SessionRecordList::from_proven_bounded(
                                    view.sessions().into_iter().cloned().collect(),
                                ),
                                disposition,
                                context_status,
                                context_warning: validated.context_warning(),
                                event_log_tail_health: validated.event_log_tail_health(),
                                event_log_digest_status: validated.event_log_digest_status(),
                                context_log_tail_health: validated.context_log_tail_health(),
                                context_log_digest_status: validated.context_log_digest_status(),
                                provenance_log_tail_health,
                                accepted_events,
                                rejected_events,
                                admission_count,
                                scope_rollup,
                                jobs,
                                final_context,
                            },
                        )
                    })
            },
        )
    })
}

#[cfg(test)]
#[path = "../tests/unit/status.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/status.rs"]
mod proptests;
