//! Product-executed external gate `WorkerPort` decorator composing
//! `OrderedConcurrentCliWorkerPort` with direct external gate command execution.

use core::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, CommandStdin, ConcurrentCliWorkerPort,
    OrderedConcurrentCliWorkerPort, ProcessError, ProcessFailure, ProcessSpawner, SpawnedProcess,
    WorkingDir,
};
use symbiote_context::Context;
use symbiote_kernel::{EpochMillis, FailureKind, JobId};
use symbiote_plan::{GATE_FAIL_GUARD, GATE_PASS_GUARD, TaskAttempt, TaskId};
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, JobDeadlineTarget, JobReportCursor, JobReportSeq,
    PerJobReportOrderer, ProducerProvenance, SequencedWorkerReport, SessionBinding,
    SteeringGuidance, TempIdPort, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
    WorkerRetentionState, WorkerSessionError,
};

use super::gates::{
    GateCommandSpec, format_gate_failure_context, format_gate_pass_context,
    format_gate_timeout_context,
};
use super::routing::PinnedWorktreeSpawner;
use symbiote_adapter_cli::TaskRouteKey;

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
    pub(crate) attempt: TaskAttempt,
    pub(crate) working_dir: WorkingDir,
    pub(crate) commands: Vec<GateCommandSpec>,
}

/// Deterministic lookup table of product-executed external gate routes.
pub(crate) type GateRouteTable = BTreeMap<TaskRouteKey, GateTaskRoute>;

struct ActiveGateJob<H> {
    route: GateTaskRoute,
    cmd_index: usize,
    handle: H,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePollSource {
    Cli,
    Gate,
}

/// Composite [`WorkerPort`] routing `PlanStepKind::Gate` jobs to product-executed
/// immutable external gate commands and all other jobs to [`OrderedConcurrentCliWorkerPort`].
pub(crate) struct PlanGateWorkerPort<S: ProcessSpawner, Clk: ClockPort, T: TempIdPort> {
    cli_worker:
        OrderedConcurrentCliWorkerPort<PinnedWorktreeSpawner<SharedSpawner<S>, Clk>, Clk, T>,
    gate_spawner: PinnedWorktreeSpawner<SharedSpawner<S>, Clk>,
    clock: Clk,
    gate_routes: GateRouteTable,
    gate_jobs: BTreeMap<JobId, ActiveGateJob<S::Handle>>,
    gate_orderer: PerJobReportOrderer<String>,
    gate_next_seq: BTreeMap<JobId, JobReportSeq>,
    active_poll_source: Option<ActivePollSource>,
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
            gate_jobs: BTreeMap::new(),
            gate_orderer: PerJobReportOrderer::new(),
            gate_next_seq: BTreeMap::new(),
            active_poll_source: None,
        }
    }

    pub(crate) const fn cli_inner(
        &self,
    ) -> &ConcurrentCliWorkerPort<PinnedWorktreeSpawner<SharedSpawner<S>, Clk>, Clk, T> {
        self.cli_worker.inner()
    }

    fn enqueue_gate_report(&mut self, report: WorkerReport<String>) {
        let job = report.job_id();
        self.gate_orderer.register_job(job);
        let seq = self.gate_next_seq.get(&job).copied().unwrap_or(JobReportSeq::INITIAL);
        let next = seq.next().unwrap_or(seq);
        let _ = self.gate_next_seq.insert(job, next);
        let _ = self.gate_orderer.enqueue(SequencedWorkerReport { seq, report });
    }

    fn spawn_gate_command(
        &mut self,
        route: &GateTaskRoute,
        cmd_index: usize,
    ) -> Result<S::Handle, ProcessError> {
        let cmd = &route.commands[cmd_index];
        let spec = CommandSpec {
            program: cmd.program.clone(),
            args: cmd.args.clone(),
            stdin: CommandStdin::empty(),
            working_dir: Some(route.working_dir.clone()),
        };
        let timeout = cmd.timeout_secs.unwrap_or(CliTimeoutSecs::DEFAULT);
        let env_policy = ChildEnvPolicy::minimal();
        self.gate_spawner.spawn_with_env_policy(&spec, &env_policy, Some(timeout), None).map_err(
            |failure| match failure {
                ProcessFailure::Terminal(err) => err,
                ProcessFailure::Unconfirmed { error, mut stop_handle } => {
                    if let Some(handle) = stop_handle.as_mut() {
                        drop(handle.kill());
                    }
                    error
                }
            },
        )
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
        match self.spawn_gate_command(&route, 0) {
            Ok(handle) => {
                drop(self.gate_jobs.insert(job_id, ActiveGateJob { route, cmd_index: 0, handle }));
            }
            Err(ProcessError::TimedOut { timeout }) => {
                let feedback = format_gate_timeout_context(
                    &route.task_id,
                    route.attempt,
                    &route.commands[0],
                    timeout,
                );
                self.enqueue_gate_report(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GATE_FAIL_GUARD,
                    context_delta: vec![feedback],
                    expansion: None,
                });
            }
            Err(_) => {
                self.enqueue_gate_report(WorkerReport::Failed {
                    job: job_id,
                    reason: FailureKind::CapabilityError,
                });
            }
        }
    }

    fn handle_completed_gate_command(
        &mut self,
        job_id: JobId,
        finished: ActiveGateJob<S::Handle>,
        output: &symbiote_adapter_cli::ProcessOutput,
    ) {
        if !output.exit.is_success() {
            let feedback = format_gate_failure_context(
                &finished.route.task_id,
                finished.route.attempt,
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
                finished.route.attempt,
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
        match self.spawn_gate_command(&finished.route, next_index) {
            Ok(handle) => {
                drop(self.gate_jobs.insert(
                    job_id,
                    ActiveGateJob { route: finished.route, cmd_index: next_index, handle },
                ));
            }
            Err(ProcessError::TimedOut { timeout }) => {
                let feedback = format_gate_timeout_context(
                    &finished.route.task_id,
                    finished.route.attempt,
                    &finished.route.commands[next_index],
                    timeout,
                );
                self.enqueue_gate_report(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GATE_FAIL_GUARD,
                    context_delta: vec![feedback],
                    expansion: None,
                });
            }
            Err(_) => {
                self.enqueue_gate_report(WorkerReport::Failed {
                    job: job_id,
                    reason: FailureKind::CapabilityError,
                });
            }
        }
    }

    fn advance_gate_jobs(&mut self) {
        let active_jobs = core::mem::take(&mut self.gate_jobs);
        for (job_id, mut active) in active_jobs {
            match active.handle.try_wait() {
                Ok(None) => {
                    drop(self.gate_jobs.insert(job_id, active));
                }
                Ok(Some(output)) => {
                    self.handle_completed_gate_command(job_id, active, &output);
                }
                Err(ProcessError::TimedOut { timeout }) => {
                    let feedback = format_gate_timeout_context(
                        &active.route.task_id,
                        active.route.attempt,
                        &active.route.commands[active.cmd_index],
                        timeout,
                    );
                    self.enqueue_gate_report(WorkerReport::Succeeded {
                        job: job_id,
                        outcome: GATE_FAIL_GUARD,
                        context_delta: vec![feedback],
                        expansion: None,
                    });
                }
                Err(_) => {
                    self.enqueue_gate_report(WorkerReport::Failed {
                        job: job_id,
                        reason: FailureKind::CapabilityError,
                    });
                }
            }
        }
    }

    fn has_gate_retained_work(&self) -> bool {
        !self.gate_jobs.is_empty() || self.gate_orderer.has_any_pending()
    }
}

impl<S: ProcessSpawner, Clk: ClockPort + Clone, T: TempIdPort> WorkerPort<String>
    for PlanGateWorkerPort<S, Clk, T>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let key = TaskRouteKey::for_job(&job);
        if let Some(route) = self.gate_routes.get(&key).cloned() {
            self.start_gate_job(job.job_id, route);
            Ok(())
        } else {
            self.cli_worker.dispatch(job)
        }
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        let key = TaskRouteKey::for_job(&job);
        if let Some(route) = self.gate_routes.get(&key).cloned() {
            self.start_gate_job(job.job_id, route);
            Ok(())
        } else {
            self.cli_worker.dispatch_with_guidance(job, guidance)
        }
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        if let Some(mut active) = self.gate_jobs.remove(&job) {
            drop(active.handle.kill());
            if let CancelSignal::Requested(cancel_event) = signal {
                self.enqueue_gate_report(WorkerReport::CancelAcknowledged { job, cancel_event });
                self.enqueue_gate_report(WorkerReport::Failed {
                    job,
                    reason: FailureKind::Cancelled,
                });
            }
        } else {
            self.cli_worker.send_cancel(job, signal);
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.advance_gate_jobs();
        if let Some(seq_rep) = self.gate_orderer.poll_sequenced() {
            return Some(seq_rep.report);
        }
        self.cli_worker.poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        match self.active_poll_source {
            Some(ActivePollSource::Gate) => return self.gate_orderer.poll_durable(),
            Some(ActivePollSource::Cli) => return self.cli_worker.poll_durable_report(),
            None => {}
        }
        self.advance_gate_jobs();
        if let Some(rep) = self.gate_orderer.poll_durable() {
            self.active_poll_source = Some(ActivePollSource::Gate);
            return Some(rep);
        }
        if let Some(rep) = self.cli_worker.poll_durable_report() {
            self.active_poll_source = Some(ActivePollSource::Cli);
            return Some(rep);
        }
        None
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        self.advance_gate_jobs();
        if let Some(rep) = self.gate_orderer.poll_sequenced() {
            return Some(rep);
        }
        self.cli_worker.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        match self.active_poll_source {
            Some(ActivePollSource::Gate) => {
                self.gate_orderer.acknowledge(job);
                if self.gate_orderer.unacknowledged_report().is_none() {
                    self.active_poll_source = None;
                }
            }
            Some(ActivePollSource::Cli) => {
                self.cli_worker.acknowledge_report(job);
                if self.cli_worker.unacknowledged_report().is_none() {
                    self.active_poll_source = None;
                }
            }
            None => {
                self.gate_orderer.acknowledge(job);
                self.cli_worker.acknowledge_report(job);
            }
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        match self.active_poll_source {
            Some(ActivePollSource::Gate) => self.gate_orderer.unacknowledged_report(),
            Some(ActivePollSource::Cli) => self.cli_worker.unacknowledged_report(),
            None => self
                .gate_orderer
                .unacknowledged_report()
                .or_else(|| self.cli_worker.unacknowledged_report()),
        }
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        match self.active_poll_source {
            Some(ActivePollSource::Gate) => self.gate_orderer.unacknowledged_seq(),
            Some(ActivePollSource::Cli) => self.cli_worker.unacknowledged_report_seq(),
            None => self
                .gate_orderer
                .unacknowledged_seq()
                .or_else(|| self.cli_worker.unacknowledged_report_seq()),
        }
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
