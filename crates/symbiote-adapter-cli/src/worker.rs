//! `WorkerPort` implementation driving local `agy` and `codex` CLIs through [`ProcessRunner`].

mod concurrent_port;
mod diagnostics;
mod live_process;
mod prepare;
mod schema_temp;
mod sync_port;

use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::PatternId;
use symbiote_kernel::JobId;
#[cfg(doc)]
use symbiote_runtime::WorkerPort;
use symbiote_runtime::{
    CancelSignal, ClockPort, EpochMillis, JobReportCursor, JobReportSeq, JobReportSequencer,
    MonotonicInstant, OrderedWorkerPort, OsTempIdPort, SequencedWorkerReport, SystemClock,
    WorkerReport, WorkerSessionContextSlot,
};

pub use self::diagnostics::{
    CliFailureClass, CliFailureDiagnostic, CliFailureDiagnosticError, CliFailureSummary,
    CliFailureSummaryError, MAX_FAILURE_SUMMARY_BYTES, SingleLineSummary, SingleLineSummaryError,
    WorkerProgressTelemetry,
};

#[cfg(test)]
use self::diagnostics::{
    BoundedSummaryText, MAX_RETAINED_FAILURE_DIAGNOSTICS, sanitize_single_line,
};
use self::diagnostics::{
    CliFailureKind, CompletedTelemetryCache, FailureDiagnosticCache, diagnostic_from_process_error,
};
#[cfg(test)]
use self::live_process::MAX_STOPPING_KILL_ATTEMPTS;
use self::live_process::{InFlightCliJob, check_deadline_expired};
use self::prepare::RenderedCliJob;
#[cfg(test)]
use self::prepare::{append_steering_guidance, effective_cli_timeout, prepare_cli_job};
use self::schema_temp::CodexSchemaTempFile;
#[cfg(all(test, unix))]
use self::schema_temp::says_that_process_is_dead;
#[cfg(test)]
use self::schema_temp::{
    CODEX_SCHEMA_DIR_PREFIX, MAX_STALE_SCHEMA_SWEEP_ENTRIES, SchemaSweepCursor, SchemaSweepStats,
    is_ascii_digits, is_process_dead, parse_codex_schema_dir_pid,
    sweep_stale_schema_dirs_with_cursor, sweep_stale_schema_entries, try_remove_stale_schema_dir,
};
use crate::orphans::LastStop;
use crate::provider::CliProviderConfig;
use crate::routing::CapabilityTaskRouter;
#[cfg(all(test, unix))]
use crate::runner::Answer;
use crate::runner::{
    BoxedSpawnedProcess, ProcessError, ProcessRunner, ProcessSpawner, ProcessStopStatus,
    SpawnedProcess, ThreadedProcessSpawner,
};

/// A live worker whose stop attempts ran out without confirmation.
#[derive(Debug, PartialEq, Eq)]
pub struct UnconfirmedStop<'a> {
    /// Why the worker was asked to stop.
    pub reason: CliFailureDiagnostic,
    /// Safe single-line summary of the last failed stop attempt.
    pub last_error: &'a str,
    /// The leader exited on its own and its output is held until confirmation.
    pub answer_held: bool,
}

#[derive(Debug)]
struct UnconfirmedCliStop {
    handle: LastStop<BoxedSpawnedProcess>,
    diagnostic: CliFailureDiagnostic,
    _schema_file: Option<CodexSchemaTempFile>,
}

impl UnconfirmedCliStop {
    /// Keep a process whose run failed and whose stop is not confirmed. If a time limit of its
    /// `Job` has been reached by now, it is kept as timed out, whatever the error says.
    fn after_failed_run(
        error: &ProcessError,
        handle: LastStop<BoxedSpawnedProcess>,
        schema_file: Option<CodexSchemaTempFile>,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &dyn ClockPort,
    ) -> Self {
        let (expired, _) = check_deadline_expired(deadline, deadline_epoch_ms, clock);
        let diagnostic = if expired {
            CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None)
        } else {
            diagnostic_from_process_error(error)
        };
        Self { handle, diagnostic, _schema_file: schema_file }
    }

    fn poll_confirmed(
        &mut self,
        job_id: JobId,
    ) -> Option<(WorkerReport<String>, CliFailureDiagnostic)> {
        let handle = self.handle.as_mut()?;
        match handle.poll_stop_status_after_kill_exhaustion() {
            ProcessStopStatus::ConfirmedStopped(_)
            | ProcessStopStatus::ConfirmedWithOutput { .. } => {
                self.handle.drop_stopped();
                let diag = self.diagnostic.clone();
                let report = WorkerReport::Failed { job: job_id, reason: diag.reason() };
                Some((report, diag))
            }
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => None,
        }
    }
}

#[derive(Debug)]
struct PendingCliJob {
    job_id: JobId,
    deadline_epoch_ms: Option<EpochMillis>,
    rendered: RenderedCliJob,
    cancel_signal: Option<CancelSignal>,
}

/// Type alias for a [`CliWorkerPort`] wrapped in [`OrderedWorkerPort`] to enforce
/// monotonic per-job report delivery.
pub type OrderedCliWorkerPort<R, C = SystemClock, T = OsTempIdPort> =
    OrderedWorkerPort<CliWorkerPort<R, C, T>, String>;

/// Type alias for a [`ConcurrentCliWorkerPort`] wrapped in [`OrderedWorkerPort`]
/// to enforce monotonic per-job report delivery.
pub type OrderedConcurrentCliWorkerPort<S, C = SystemClock, T = OsTempIdPort> =
    OrderedWorkerPort<ConcurrentCliWorkerPort<S, C, T>, String>;

#[derive(Debug)]
struct CliReportLatch {
    unacked: Option<(WorkerReport<String>, Option<JobReportSeq>)>,
    sequencer: JobReportSequencer,
}

impl CliReportLatch {
    const fn new() -> Self {
        Self { unacked: None, sequencer: JobReportSequencer::new() }
    }

    fn register_job(&mut self, job: JobId) {
        self.sequencer.register_job(job);
    }

    fn restore_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.sequencer.restore_cursor(job, cursor);
    }

    fn take_unacked(&mut self) -> Option<WorkerReport<String>> {
        self.unacked.take().map(|(report, _)| report)
    }

    fn consume_next(&mut self, report: WorkerReport<String>) -> WorkerReport<String> {
        let _ = self.sequencer.next_seq(report.job_id(), report.is_terminal());
        report
    }

    fn peek_unacked(&self) -> Option<WorkerReport<String>> {
        self.unacked.as_ref().map(|(report, _)| report.clone())
    }

    fn peek_unacked_seq(&self) -> Option<JobReportSeq> {
        self.unacked.as_ref().and_then(|(_, seq)| *seq)
    }

    fn peek_unacked_sequenced(&self) -> Option<SequencedWorkerReport<String>> {
        self.unacked.as_ref().and_then(|(report, seq)| {
            seq.map(|s| SequencedWorkerReport { seq: s, report: report.clone() })
        })
    }

    fn latch_next(&mut self, report: WorkerReport<String>) -> WorkerReport<String> {
        let seq = self.sequencer.next_seq(report.job_id(), report.is_terminal());
        self.unacked = Some((report.clone(), seq));
        report
    }

    fn acknowledge(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|(report, _)| report.job_id() == job) {
            self.unacked = None;
        }
    }

    fn unacked_job(&self) -> Option<JobId> {
        self.unacked.as_ref().map(|(report, _)| report.job_id())
    }
}

/// [`WorkerPort`] adapter that executes atomic `Job`s synchronously through a local CLI provider.
///
/// Defers subprocess invocation until [`WorkerPort::poll_report`] drains the
/// queued `Started` report so pre-execution [`WorkerPort::send_cancel`] calls
/// emit `CancelAcknowledged` (for [`CancelSignal::Requested`]) and
/// `Failed(Cancelled)` without spawning any child process.
#[derive(Debug)]
pub struct CliWorkerPort<R, C = SystemClock, T = OsTempIdPort> {
    config: CliProviderConfig,
    runner: R,
    clock: C,
    temp_id: T,
    catalog_ids: Vec<PatternId>,
    task_router: CapabilityTaskRouter,
    session: WorkerSessionContextSlot<String>,
    pending: VecDeque<PendingCliJob>,
    unconfirmed_stops: BTreeMap<JobId, UnconfirmedCliStop>,
    reports: VecDeque<WorkerReport<String>>,
    report_latch: CliReportLatch,
    failure_diagnostics: FailureDiagnosticCache,
}

impl<R> CliWorkerPort<R, SystemClock, OsTempIdPort> {
    /// Construct a [`CliWorkerPort`] with provider configuration, runner, and catalog IDs.
    #[must_use]
    pub const fn new(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock_and_temp_id(
            config,
            runner,
            SystemClock::new(),
            OsTempIdPort::new(),
            catalog_ids,
        )
    }
}

impl<R, C> CliWorkerPort<R, C, OsTempIdPort> {
    /// Construct a [`CliWorkerPort`] with an explicit [`ClockPort`] driving
    /// durable and per-job execution deadlines.
    #[must_use]
    pub const fn with_clock(
        config: CliProviderConfig,
        runner: R,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self::with_clock_and_temp_id(config, runner, clock, OsTempIdPort::new(), catalog_ids)
    }
}

/// Non-blocking [`WorkerPort`] adapter executing atomic `Job`s concurrently
/// through an injectable [`ProcessSpawner`] and monotonic [`ClockPort`].
///
/// [`WorkerPort::dispatch`] queues `Started` and starts background execution
/// immediately without waiting for completion. [`WorkerPort::poll_report`]
/// drains queued lifecycle reports, enforces per-job wall-clock deadlines via
/// [`ClockPort`], and polls active handles via [`SpawnedProcess::try_wait`]
/// without blocking, returning `None` while all spawned processes remain active
/// so `Coordinator` can admit parallel work up to `Capacity(N)` or report
/// `TickOutcome::Blocked`. [`WorkerPort::send_cancel`] terminates the active
/// handle via [`SpawnedProcess::kill`]. When termination succeeds it removes
/// the job and queues `CancelAcknowledged` followed by `Failed(Cancelled)`.
/// When termination returns an error it keeps the job tracked in flight without
/// fabricating cancellation reports and retries [`SpawnedProcess::kill`] up to
/// a bounded retry ceiling on subsequent [`WorkerPort::poll_report`] calls. If
/// termination still cannot be confirmed after the retry ceiling, the handle
/// remains retained in flight so scheduler capacity is never released until
/// process exit is actually confirmed.
#[derive(Debug)]
pub struct ConcurrentCliWorkerPort<S: ProcessSpawner, C = SystemClock, T = OsTempIdPort> {
    config: CliProviderConfig,
    spawner: S,
    clock: C,
    temp_id: T,
    catalog_ids: Vec<PatternId>,
    task_router: CapabilityTaskRouter,
    session: WorkerSessionContextSlot<String>,
    in_flight: BTreeMap<JobId, InFlightCliJob<S::Handle>>,
    reports: VecDeque<WorkerReport<String>>,
    report_latch: CliReportLatch,
    failure_diagnostics: FailureDiagnosticCache,
    completed_telemetry: CompletedTelemetryCache,
}

impl<S: ProcessSpawner> ConcurrentCliWorkerPort<S, SystemClock, OsTempIdPort> {
    /// Construct a [`ConcurrentCliWorkerPort`] with provider configuration,
    /// spawner, catalog IDs, and the real-OS [`SystemClock`] and [`OsTempIdPort`].
    #[must_use]
    pub const fn new(config: CliProviderConfig, spawner: S, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock_and_temp_id(
            config,
            spawner,
            SystemClock::new(),
            OsTempIdPort::new(),
            catalog_ids,
        )
    }
}

impl<S: ProcessSpawner, C> ConcurrentCliWorkerPort<S, C, OsTempIdPort> {
    /// Construct a [`ConcurrentCliWorkerPort`] with an explicit [`ClockPort`]
    /// driving per-job wall-clock deadlines.
    ///
    /// Clock injection is construction-only so active in-flight deadlines can
    /// never be shifted across unrelated clock origins.
    #[must_use]
    pub const fn with_clock(
        config: CliProviderConfig,
        spawner: S,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self::with_clock_and_temp_id(config, spawner, clock, OsTempIdPort::new(), catalog_ids)
    }
}

impl<R: ProcessRunner + Clone + Send + 'static>
    ConcurrentCliWorkerPort<ThreadedProcessSpawner<R>, SystemClock, OsTempIdPort>
{
    /// Construct a [`ConcurrentCliWorkerPort`] wrapping a cloneable [`ProcessRunner`]
    /// in a [`ThreadedProcessSpawner`].
    #[must_use]
    pub fn from_runner(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self::new(config, ThreadedProcessSpawner::new(runner), catalog_ids)
    }
}

#[cfg(test)]
#[path = "../tests/unit/worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker.rs"]
mod proptests;
