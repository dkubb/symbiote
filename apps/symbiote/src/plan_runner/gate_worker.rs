//! Product-executed external gate `WorkerPort` decorator composing
//! `OrderedConcurrentCliWorkerPort` with direct external gate command execution.

use core::cell::RefCell;
use core::time::Duration;
use std::collections::BTreeMap;
use std::rc::Rc;

use symbiote_adapter_cli::{
    BoxedSpawnedProcess, ChildEnvPolicy, CliFailureClass, CliTimeoutSecs, CommandSpec,
    CommandStdin, ConcurrentCliWorkerPort, LastStop, MAX_STOPPING_KILL_ATTEMPTS,
    OrderedConcurrentCliWorkerPort, ProcessError, ProcessExit, ProcessFailure, ProcessOutput,
    ProcessSpawner, SpawnedProcess, TaskRoute, TaskRouteKey, WorkingDir,
};
use symbiote_context::Context;
use symbiote_kernel::{EpochMillis, FailureKind, JobId};
use symbiote_plan::{GATE_FAIL_GUARD, GATE_PASS_GUARD, TaskAttempt, TaskId, WORK_DONE_GUARD};
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, JobDeadlineTarget, JobReportCursor, JobReportSeq,
    MonotonicInstant, PerJobReportOrderer, ProducerProvenance, SequencedWorkerReport,
    SessionBinding, SteeringGuidance, TempIdPort, WorkerError, WorkerJobOwnership, WorkerPort,
    WorkerReport, WorkerRetentionState, WorkerSessionError,
};

use super::gates::{
    GateCommandSpec, format_gate_failure_context, format_gate_pass_context,
    format_gate_timeout_context, format_gate_trial_context,
};
use super::routing::PinnedWorktreeSpawner;
use crate::cli::TaskTimeout;

pub(super) fn timeout_notice(job: JobId, limit: TaskTimeout) -> String {
    format!(
        "Worker {job} timed out at the hard limit (--task-timeout {limit}) without reporting done. Work may be unfinished."
    )
}

/// Single-threaded shared [`ProcessSpawner`] adapter allowing CLI providers and
/// product-executed external gates to share one injected spawner seam.
pub(crate) struct SharedSpawner<S>(Rc<RefCell<S>>);

impl<S> SharedSpawner<S> {
    pub(crate) fn new(spawner: S) -> Self {
        Self(Rc::new(RefCell::new(spawner)))
    }
}

impl<S> Clone for SharedSpawner<S> {
    #[inline]
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<S: ProcessSpawner> ProcessSpawner for SharedSpawner<S> {
    type Handle = S::Handle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.0.borrow().max_timeout()
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.0.borrow_mut().spawn(spec)
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.0.borrow_mut().spawn_with_timeout(spec, timeout)
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.0.borrow_mut().spawn_with_budget(spec, timeout, budget_ms)
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.0.borrow_mut().spawn_with_stop_handle(spec, timeout, budget_ms)
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.0.borrow_mut().spawn_with_env_policy(spec, env_policy, timeout, budget_ms)
    }
}

/// Immutable external verification gate route bound to one `(scope, transition, capability)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateTaskRoute {
    pub(crate) task_id: TaskId,
    /// A trial runs one marked command before any attempt.
    pub(crate) attempt: Option<TaskAttempt>,
    pub(crate) working_dir: WorkingDir,
    pub(crate) commands: Vec<GateCommandSpec>,
}

/// Deterministic lookup table of product-executed external gate routes.
pub(crate) type GateRouteTable = BTreeMap<TaskRouteKey, GateTaskRoute>;

struct GateCommand {
    route: GateTaskRoute,
    cmd_index: usize,
    started: MonotonicInstant,
    limit: CliTimeoutSecs,
}

impl GateCommand {
    fn deadline(&self) -> MonotonicInstant {
        self.started.saturating_add_millis(self.limit.as_millis())
    }
}

enum ActiveGateJob<H> {
    Running {
        command: GateCommand,
        handle: H,
    },
    Stopping {
        command: GateCommand,
        handle: GateStopHandle<H>,
        reason: GateStopReason,
        attempts: StopAttempts,
    },
}

enum GateStopReason {
    Error(ProcessError),
    Cancelled(CancelSignal),
}

enum GateStopHandle<H> {
    Started(H),
    FailedStart(LastStop<BoxedSpawnedProcess>),
}

enum StopAttempts {
    Remaining(u16),
    Unconfirmed(&'static str),
}

const GATE_STOP_ATTEMPTS: StopAttempts = StopAttempts::Remaining(MAX_STOPPING_KILL_ATTEMPTS);

pub(super) struct StopNotice<'a> {
    pub job: JobId,
    pub now_ms: u64,
    pub elapsed_ms: u64,
    pub timeout: TaskTimeout,
    pub reason: CliFailureClass,
    pub diagnostic: &'a str,
    pub last_error: &'a str,
    pub answer_held: bool,
    /// Without a stop handle, waiting cannot settle the doubt.
    pub can_confirm: bool,
}

impl StopAttempts {
    /// Only a confirmed status ends the wait, even if the kill succeeded.
    fn poll(self, handle: &mut impl SpawnedProcess) -> Result<Option<ProcessOutput>, Self> {
        let Self::Remaining(left) = self else {
            let status = handle.poll_stop_status_after_kill_exhaustion();
            return if status.is_confirmed() { Ok(status.into_output()) } else { Err(self) };
        };
        // Never include text from the program or its handle in a notice.
        let error = match handle.kill() {
            Ok(()) => "stop not confirmed",
            Err(ProcessError::IoFailed(_)) => "process stop I/O failed",
            Err(_) => "process stop failed",
        };
        let status = handle.poll_stop_status();
        if status.is_confirmed() {
            Ok(status.into_output())
        } else if left == 1 {
            Err(Self::Unconfirmed(error))
        } else {
            Err(Self::Remaining(left - 1))
        }
    }
}

impl<H: SpawnedProcess> GateStopHandle<H> {
    /// Nothing is left that could confirm the stop.
    fn is_lost(&self) -> bool {
        matches!(self, Self::FailedStart(stop) if stop.as_ref().is_none())
    }

    fn poll(&mut self, attempts: StopAttempts) -> Result<Option<ProcessOutput>, StopAttempts> {
        match self {
            Self::Started(handle) => attempts.poll(handle),
            Self::FailedStart(stop) => {
                let Some(handle) = stop.as_mut() else {
                    return Err(StopAttempts::Unconfirmed("no stop handle"));
                };
                let output = attempts.poll(handle)?;
                stop.drop_stopped();
                Ok(output)
            }
        }
    }
}

/// Composite [`WorkerPort`] routing gate and trial jobs to product-executed
/// immutable external gate commands and all other jobs to [`OrderedConcurrentCliWorkerPort`].
pub(crate) struct PlanGateWorkerPort<S: ProcessSpawner, Clk: ClockPort, T: TempIdPort> {
    cli_worker:
        OrderedConcurrentCliWorkerPort<PinnedWorktreeSpawner<SharedSpawner<S>, Clk>, Clk, T>,
    gate_spawner: PinnedWorktreeSpawner<SharedSpawner<S>, Clk>,
    clock: Clk,
    gate_routes: GateRouteTable,
    work_deadlines: BTreeMap<JobId, EpochMillis>,
    // Keep the translated report stable until the coordinator acknowledges it.
    timed_out_work: Option<JobId>,
    gate_jobs: BTreeMap<JobId, ActiveGateJob<S::Handle>>,
    gate_orderer: PerJobReportOrderer<String>,
    gate_next_seq: BTreeMap<JobId, JobReportSeq>,
}

impl<S: ProcessSpawner, Clk: ClockPort + Clone, T: TempIdPort> PlanGateWorkerPort<S, Clk, T> {
    pub(crate) const fn new(
        cli_worker: OrderedConcurrentCliWorkerPort<
            PinnedWorktreeSpawner<SharedSpawner<S>, Clk>,
            Clk,
            T,
        >,
        gate_spawner: PinnedWorktreeSpawner<SharedSpawner<S>, Clk>,
        clock: Clk,
        gate_routes: GateRouteTable,
    ) -> Self {
        Self {
            cli_worker,
            gate_spawner,
            clock,
            gate_routes,
            work_deadlines: BTreeMap::new(),
            timed_out_work: None,
            gate_jobs: BTreeMap::new(),
            gate_orderer: PerJobReportOrderer::new(),
            gate_next_seq: BTreeMap::new(),
        }
    }

    pub(crate) const fn cli_inner(
        &self,
    ) -> &ConcurrentCliWorkerPort<PinnedWorktreeSpawner<SharedSpawner<S>, Clk>, Clk, T> {
        self.cli_worker.inner()
    }

    pub(super) fn task_router_mut(&mut self) -> &mut symbiote_adapter_cli::CapabilityTaskRouter {
        self.cli_worker.inner_mut().task_router_mut()
    }

    pub(crate) const fn clock(&self) -> &Clk {
        &self.clock
    }

    /// The runner checks for a timeout on poll. Wake for each command, even
    /// when several commands share a gate job with a later overall deadline.
    pub(super) fn next_gate_wait(&self) -> Duration {
        use ActiveGateJob::{Running, Stopping};

        self.gate_jobs
            .values()
            .map(|job| match job {
                Running { command, .. } => Duration::from_millis(
                    command.deadline().saturating_duration_since(self.clock.now()).max(1),
                ),
                Stopping { handle, .. } if handle.is_lost() => Duration::MAX,
                Stopping { .. } => {
                    Duration::from_millis(u64::from(crate::cli::DEFAULT_POLL_INTERVAL_MS))
                }
            })
            .min()
            .unwrap_or(Duration::MAX)
    }

    pub(super) fn unconfirmed_gate_stops(&self) -> Vec<StopNotice<'static>> {
        let mut notices = Vec::new();
        for (&job, active) in &self.gate_jobs {
            let ActiveGateJob::Stopping { command, handle, reason, attempts } = active else {
                continue;
            };
            let StopAttempts::Unconfirmed(last_error) = attempts else { continue };
            let reason = match reason {
                GateStopReason::Cancelled(_) => CliFailureClass::Cancelled,
                GateStopReason::Error(ProcessError::TimedOut { .. }) => CliFailureClass::TimedOut,
                GateStopReason::Error(_) => match handle {
                    GateStopHandle::Started(_) => CliFailureClass::PollFailed,
                    GateStopHandle::FailedStart(_) => CliFailureClass::SpawnFailed,
                },
            };
            let now = self.clock.now();
            notices.push(StopNotice {
                job,
                now_ms: now.as_millis(),
                elapsed_ms: now.saturating_duration_since(command.started),
                timeout: command.limit.into(),
                reason,
                diagnostic: reason.default_summary(),
                last_error,
                answer_held: false,
                can_confirm: !handle.is_lost(),
            });
        }
        notices
    }

    fn enqueue_gate_report(&mut self, report: WorkerReport<String>) {
        let job = report.job_id();
        self.gate_orderer.register_job(job);
        let seq = self.gate_next_seq.get(&job).copied().unwrap_or(JobReportSeq::INITIAL);
        let next = seq.next().unwrap_or(seq);
        let _ = self.gate_next_seq.insert(job, next);
        let _ = self.gate_orderer.enqueue(SequencedWorkerReport { seq, report });
    }

    fn start_gate_job(&mut self, job_id: JobId, route: GateTaskRoute) {
        self.enqueue_gate_report(WorkerReport::Started { job: job_id });
        if route.commands.is_empty() {
            self.enqueue_gate_report(WorkerReport::Failed {
                job: job_id,
                reason: FailureKind::ValidationRejected,
            });
            return;
        }
        self.start_gate_command(job_id, route, 0);
    }

    fn start_gate_command(&mut self, job: JobId, route: GateTaskRoute, cmd_index: usize) {
        let cmd = &route.commands[cmd_index];
        let spec = CommandSpec {
            program: cmd.program.clone(),
            args: cmd.args.clone(),
            stdin: CommandStdin::empty(),
            working_dir: Some(route.working_dir.clone()),
        };
        let timeout = cmd.timeout_secs.unwrap_or(CliTimeoutSecs::DEFAULT);
        let limit = timeout.min(self.gate_spawner.max_timeout().unwrap_or(CliTimeoutSecs::MAX));
        let started = self.clock.now();
        let env_policy = ChildEnvPolicy::minimal();
        let command = GateCommand { route, cmd_index, started, limit };
        let mut start =
            self.gate_spawner.spawn_with_env_policy(&spec, &env_policy, Some(timeout), None);
        // A spawner can label an error terminal even when the program may still run.
        if let Err(ProcessFailure::Terminal(error)) = start {
            start = Err(ProcessFailure::from_error(error));
        }
        match start {
            Ok(handle) => {
                drop(self.gate_jobs.insert(job, ActiveGateJob::Running { command, handle }));
            }
            Err(ProcessFailure::Terminal(error)) => self.report_gate_error(job, &command, &error),
            Err(ProcessFailure::Unconfirmed { error, stop_handle }) => self.stop_failed_gate(
                job,
                command,
                GateStopHandle::FailedStart(LastStop::new(stop_handle)),
                error,
            ),
        }
    }

    fn stop_failed_gate(
        &mut self,
        job: JobId,
        command: GateCommand,
        handle: GateStopHandle<S::Handle>,
        mut error: ProcessError,
    ) {
        // A failed stop can hide the timeout that caused it.
        if self.clock.now().has_reached(command.deadline()) {
            error = ProcessError::TimedOut { timeout: command.limit };
        }
        self.poll_gate_stop(job, command, handle, GateStopReason::Error(error), GATE_STOP_ATTEMPTS);
    }

    fn poll_gate_stop(
        &mut self,
        job: JobId,
        command: GateCommand,
        mut handle: GateStopHandle<S::Handle>,
        reason: GateStopReason,
        attempts: StopAttempts,
    ) {
        let output = match handle.poll(attempts) {
            Ok(output) => output,
            Err(attempts) => {
                drop(
                    self.gate_jobs
                        .insert(job, ActiveGateJob::Stopping { command, handle, reason, attempts }),
                );
                return;
            }
        };
        match reason {
            GateStopReason::Error(error) => self.report_gate_error(job, &command, &error),
            GateStopReason::Cancelled(CancelSignal::Requested(cancel_event)) => {
                self.enqueue_gate_report(WorkerReport::CancelAcknowledged { job, cancel_event });
                self.enqueue_gate_report(WorkerReport::Failed {
                    job,
                    reason: FailureKind::Cancelled,
                });
            }
            GateStopReason::Cancelled(CancelSignal::Interrupted) => {
                if self.clock.now().has_reached(command.deadline()) {
                    self.report_gate_error(
                        job,
                        &command,
                        &ProcessError::TimedOut { timeout: command.limit },
                    );
                } else if let Some(output) = output
                    // The signal may have reached the command too. That is no failed check.
                    && output.exit != ProcessExit::Signaled
                    && (!output.exit.is_success()
                        || command.cmd_index + 1 == command.route.commands.len())
                {
                    self.handle_completed_gate_command(job, command, &output);
                } else {
                    self.enqueue_gate_report(WorkerReport::InDoubt { job });
                }
            }
            GateStopReason::Cancelled(CancelSignal::FenceRetired) => {}
        }
    }

    fn report_gate_error(&mut self, job: JobId, command: &GateCommand, error: &ProcessError) {
        let route = &command.route;
        let report = match (error, route.attempt) {
            (ProcessError::TimedOut { timeout }, Some(attempt)) => WorkerReport::Succeeded {
                job,
                outcome: GATE_FAIL_GUARD,
                context_delta: vec![format_gate_timeout_context(
                    &route.task_id,
                    attempt,
                    &route.commands[command.cmd_index],
                    *timeout,
                )],
                expansion: None,
            },
            (ProcessError::TimedOut { .. }, None) => {
                WorkerReport::Failed { job, reason: FailureKind::TimedOut }
            }
            _ => WorkerReport::Failed { job, reason: FailureKind::CapabilityError },
        };
        self.enqueue_gate_report(report);
    }

    fn handle_completed_gate_command(
        &mut self,
        job_id: JobId,
        finished: GateCommand,
        output: &symbiote_adapter_cli::ProcessOutput,
    ) {
        let Some(attempt) = finished.route.attempt else {
            // An absent exit code cannot demonstrate a regression.
            let report = match output.exit.exit_code() {
                None => {
                    WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                }
                Some(code) => WorkerReport::Succeeded {
                    job: job_id,
                    outcome: if output.exit.is_success() {
                        GATE_PASS_GUARD
                    } else {
                        GATE_FAIL_GUARD
                    },
                    context_delta: vec![format_gate_trial_context(
                        &finished.route.task_id,
                        &finished.route.commands[0],
                        code,
                        &output.stdout,
                        &output.stderr,
                    )],
                    expansion: None,
                },
            };
            self.enqueue_gate_report(report);
            return;
        };
        if !output.exit.is_success() {
            let feedback = format_gate_failure_context(
                &finished.route.task_id,
                attempt,
                &finished.route.commands[finished.cmd_index],
                output.exit,
                &output.stdout,
                &output.stderr,
            );
            self.enqueue_gate_report(WorkerReport::Succeeded {
                job: job_id,
                outcome: GATE_FAIL_GUARD,
                context_delta: vec![feedback],
                expansion: None,
            });
            return;
        }
        let next_index = finished.cmd_index + 1;
        if next_index >= finished.route.commands.len() {
            let pass_msg = format_gate_pass_context(
                &finished.route.task_id,
                attempt,
                finished.route.commands.len(),
            );
            self.enqueue_gate_report(WorkerReport::Succeeded {
                job: job_id,
                outcome: GATE_PASS_GUARD,
                context_delta: vec![pass_msg],
                expansion: None,
            });
            return;
        }
        self.start_gate_command(job_id, finished.route, next_index);
    }

    fn advance_gate_jobs(&mut self) {
        use ActiveGateJob::{Running, Stopping};

        let active_jobs = core::mem::take(&mut self.gate_jobs);
        for (job, active) in active_jobs {
            match active {
                Stopping { command, handle, reason, attempts } => {
                    self.poll_gate_stop(job, command, handle, reason, attempts);
                }
                Running { command, mut handle } => match handle.try_wait() {
                    Ok(None) => {
                        drop(self.gate_jobs.insert(job, Running { command, handle }));
                    }
                    Ok(Some(output)) => self.handle_completed_gate_command(job, command, &output),
                    Err(error) => {
                        self.stop_failed_gate(job, command, GateStopHandle::Started(handle), error);
                    }
                },
            }
        }
    }

    fn has_gate_retained_work(&self) -> bool {
        !self.gate_jobs.is_empty() || self.gate_orderer.has_any_pending()
    }

    // Only a terminal CLI report can send timed-out work to verification. Both inactivity and
    // wall-clock expiry map to TimedOut in the kernel. A startup failure
    // has no completed process telemetry.
    fn observe_cli_report(&mut self, report: &WorkerReport<String>) {
        if !report.is_terminal() {
            return;
        }
        let job = report.job_id();
        let Some(deadline) = self.work_deadlines.remove(&job) else { return };
        let cli = self.cli_inner();
        if matches!(report, WorkerReport::Failed { reason: FailureKind::TimedOut, .. })
            && cli.failure_diagnostic(job).is_some_and(|d| d.class() == CliFailureClass::TimedOut)
            && let Some(run) = cli.completed_job_telemetry(job)
            && (run.elapsed_ms >= cli.config().timeout_secs.as_millis()
                || self.clock.now_epoch_millis().has_reached(deadline))
        {
            self.timed_out_work = Some(job);
        }
    }

    fn work_report(&self, report: WorkerReport<String>) -> WorkerReport<String> {
        let job = report.job_id();
        if self.timed_out_work != Some(job) {
            return report;
        }
        // The compiled gate consumes only WORK_DONE_GUARD. This is permission
        // to verify, not a provider answer. Its event points to this Context.
        WorkerReport::Succeeded {
            job,
            outcome: WORK_DONE_GUARD,
            context_delta: vec![timeout_notice(job, self.cli_inner().config().timeout_secs.into())],
            expansion: None,
        }
    }
}

impl<S: ProcessSpawner, Clk: ClockPort + Clone, T: TempIdPort> WorkerPort<String>
    for PlanGateWorkerPort<S, Clk, T>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        let key = TaskRouteKey::for_job(&job);
        if let Some(route) = self.gate_routes.get(&key).cloned() {
            if self.gate_jobs.contains_key(&job.job_id) {
                return Err(WorkerError::DispatchRejected(format!(
                    "job {} is already in flight",
                    job.job_id
                )));
            }
            self.start_gate_job(job.job_id, route);
            Ok(())
        } else {
            let id = job.job_id;
            let deadline = job.deadline_epoch_ms;
            self.cli_worker.dispatch_with_guidance(job, guidance)?;
            // A validated gate policy covers every compiled task. The exact
            // CLI route excludes synthetic steps and spliced children.
            if !self.gate_routes.is_empty()
                && matches!(self.cli_inner().task_router().get(key), Some(TaskRoute::Cli(_)))
                && let Some(deadline) = deadline
                && self
                    .gate_spawner
                    .max_timeout()
                    .is_none_or(|cap| cap >= self.cli_inner().config().timeout_secs)
            {
                let _ = self.work_deadlines.insert(id, deadline);
            }
            Ok(())
        }
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        let Some(mut active) = self.gate_jobs.remove(&job) else {
            if signal != CancelSignal::Interrupted {
                let _ = self.work_deadlines.remove(&job);
            }
            self.cli_worker.send_cancel(job, signal);
            return;
        };
        match active {
            ActiveGateJob::Running { command, handle } => self.poll_gate_stop(
                job,
                command,
                GateStopHandle::Started(handle),
                GateStopReason::Cancelled(signal),
                GATE_STOP_ATTEMPTS,
            ),
            ActiveGateJob::Stopping { ref mut reason, .. } => {
                match reason {
                    GateStopReason::Cancelled(held) => *held = held.merge(signal),
                    GateStopReason::Error(_) if signal == CancelSignal::Interrupted => {}
                    GateStopReason::Error(_) => *reason = GateStopReason::Cancelled(signal),
                }
                drop(self.gate_jobs.insert(job, active));
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_sequenced_report().map(|entry| entry.report)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacknowledged_report() {
            return Some(report);
        }
        self.advance_gate_jobs();
        if let Some(rep) = self.gate_orderer.poll_durable() {
            return Some(rep);
        }
        let report = self.cli_worker.poll_durable_report()?;
        self.observe_cli_report(&report);
        Some(self.work_report(report))
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        let report = self.poll_durable_report()?;
        self.unacknowledged_report_seq().map(|seq| {
            self.acknowledge_report(report.job_id());
            SequencedWorkerReport { seq, report }
        })
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.gate_orderer.unacknowledged_report().is_some() {
            self.gate_orderer.acknowledge(job);
        } else {
            self.cli_worker.acknowledge_report(job);
            let _ = self.timed_out_work.take_if(|id| *id == job);
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.gate_orderer
            .unacknowledged_report()
            .or_else(|| self.cli_worker.unacknowledged_report().map(|r| self.work_report(r)))
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.gate_orderer
            .unacknowledged_seq()
            .or_else(|| self.cli_worker.unacknowledged_report_seq())
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.gate_jobs.contains_key(&job) || self.gate_orderer.has_pending_for_job(job) {
            WorkerJobOwnership::Owned
        } else {
            self.cli_worker.job_ownership(job)
        }
    }

    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis> {
        let key = TaskRouteKey::new(target.scope, target.transition, target.capability);
        if let Some(route) = self.gate_routes.get(&key) {
            let total_ms: u64 = route
                .commands
                .iter()
                .map(|c| c.timeout_secs.unwrap_or(CliTimeoutSecs::DEFAULT).as_millis())
                .fold(0u64, u64::saturating_add);
            let now = self.clock.now_epoch_millis();
            return Some(EpochMillis::from_millis(now.as_millis().saturating_add(total_ms)));
        }
        self.cli_worker.next_job_deadline(target)
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        if self.gate_routes.contains_key(&TaskRouteKey::for_job(job)) {
            ProducerProvenance::Synthetic
        } else {
            self.cli_worker.producer_provenance(job)
        }
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        if self.gate_routes.contains_key(&TaskRouteKey::for_job(job)) {
            ProducerProvenance::Synthetic
        } else {
            self.cli_worker.steered_producer_provenance(job, guidance)
        }
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.cli_worker.session_binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.has_gate_retained_work() {
            WorkerRetentionState::RetainingWork
        } else {
            self.cli_worker.retention_state()
        }
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        if self.cli_worker.session_binding().is_none() && self.has_gate_retained_work() {
            return Err(WorkerSessionError::DirtyUnbound);
        }
        self.cli_worker.verify_session_binding(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        if self.cli_worker.session_binding().is_none() && self.has_gate_retained_work() {
            return Err(WorkerSessionError::DirtyUnbound);
        }
        self.cli_worker.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.cli_worker.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        if self.cli_worker.session_binding().is_none() && self.has_gate_retained_work() {
            return Err(WorkerSessionError::DirtyUnbound);
        }
        self.cli_worker.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        if self.cli_worker.session_binding().is_none() && self.has_gate_retained_work() {
            return Err(WorkerSessionError::DirtyUnbound);
        }
        self.cli_worker.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.gate_orderer.restore_job_cursor(job, cursor);
        if let JobReportCursor::Next(next) = cursor {
            let _ = self
                .gate_next_seq
                .entry(job)
                .and_modify(|cur| *cur = (*cur).max(next))
                .or_insert(next);
        }
        self.cli_worker.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[SteeringGuidance]) {
        self.cli_worker.deliver_steering_guidance(job, guidance);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gate_worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/gate_worker.rs"]
mod proptests;
