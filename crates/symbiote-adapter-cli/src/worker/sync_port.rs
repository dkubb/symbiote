//! Synchronous `CliWorkerPort` execution and `WorkerPort` implementation.

use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::PatternId;
use symbiote_context::Context;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, JobReportCursor,
    JobReportSeq, OrderedWorkerPort, ProducerProvenance, SequencedWorkerReport, SessionBinding,
    SteeringGuidance, TempIdPort, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
    WorkerRetentionState, WorkerSessionContextSlot, WorkerSessionError,
    verify_worker_session_binding,
};

use super::diagnostics::{
    CliFailureDiagnostic, CliFailureKind, FailureDiagnosticCache, diagnostic_from_process_error,
};
use super::live_process::{CompletedCliJob, check_deadline_expired, complete_stopped_run};
use super::prepare::{
    AnswerFormat, PreparedCliJob, RenderedCliJob, build_cli_producer_provenance,
    effective_cli_timeout, prepare_cli_job, render_cli_job,
};
use super::schema_temp::CodexSchemaTempFile;
use super::{
    CliReportLatch, CliWorkerPort, OrderedCliWorkerPort, PendingCliJob, UnconfirmedCliStop,
    merge_cancel_signal,
};
use crate::provider::CliProviderConfig;
use crate::routing::{CapabilityTaskRouter, TaskRoute, TaskRouteKey};
use crate::run_limits::CliRunLimits;
use crate::run_verdict::StoppedRun;
use crate::runner::{
    CliTimeoutSecs, CommandSpec, ProcessError, ProcessFailure, ProcessOutput, ProcessRunner,
    UnconfirmedRun,
};

impl<R, C, T> CliWorkerPort<R, C, T> {
    /// Construct a [`CliWorkerPort`] with explicit [`ClockPort`] and
    /// [`TempIdPort`] seams.
    #[must_use]
    pub const fn with_clock_and_temp_id(
        config: CliProviderConfig,
        runner: R,
        clock: C,
        temp_id: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            runner,
            clock,
            temp_id,
            catalog_ids,
            task_router: CapabilityTaskRouter::new(),
            session: WorkerSessionContextSlot::new(),
            pending: VecDeque::new(),
            unconfirmed_stops: BTreeMap::new(),
            reports: VecDeque::new(),
            report_latch: CliReportLatch::new(),
            failure_diagnostics: FailureDiagnosticCache::new(),
        }
    }

    /// Wrap this [`CliWorkerPort`] in an [`OrderedWorkerPort`] enforcing monotonic
    /// per-job report delivery.
    #[inline]
    #[must_use]
    pub const fn into_ordered(self) -> OrderedCliWorkerPort<R, C, T> {
        OrderedWorkerPort::new(self)
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active [`TempIdPort`].
    #[inline]
    #[must_use]
    pub const fn temp_id(&self) -> &T {
        &self.temp_id
    }

    /// Attach a per-capability [`CapabilityTaskRouter`] to this worker port.
    #[must_use]
    pub fn with_task_router(mut self, task_router: CapabilityTaskRouter) -> Self {
        self.task_router = task_router;
        self
    }

    /// Borrow the active [`CliProviderConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &CliProviderConfig {
        &self.config
    }

    /// Borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &R {
        &self.runner
    }

    /// Mutably borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }

    /// Return the registered `PatternId` list advertised in rendered prompts.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in the prompts of jobs dispatched
    /// from now on. Jobs that already wait keep the list they were dispatched with.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Borrow the active [`CapabilityTaskRouter`].
    #[inline]
    #[must_use]
    pub const fn task_router(&self) -> &CapabilityTaskRouter {
        &self.task_router
    }

    /// Mutably borrow the active [`CapabilityTaskRouter`].
    #[inline]
    #[must_use]
    pub const fn task_router_mut(&mut self) -> &mut CapabilityTaskRouter {
        &mut self.task_router
    }

    /// Return the number of dispatched `Job`s still waiting to execute.
    #[inline]
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Return the structured [`CliFailureDiagnostic`] recorded for a failed `Job`, if any.
    #[inline]
    #[must_use]
    pub fn failure_diagnostic(&self, job: JobId) -> Option<&CliFailureDiagnostic> {
        self.failure_diagnostics.get(job)
    }

    /// Return why a `Job` was stopped that is still held, because the stop is not confirmed.
    ///
    /// Such a `Job` may never be reported, so this may be the only place that says why.
    #[must_use]
    pub fn held_failure_diagnostic(&self, job: JobId) -> Option<CliFailureDiagnostic> {
        self.unconfirmed_stops.get(&job).map(|stop| stop.diagnostic.clone())
    }
}

impl<R: ProcessRunner, C: ClockPort, T: TempIdPort> CliWorkerPort<R, C, T> {
    fn run_spec_with_policy(
        &mut self,
        spec: &CommandSpec,
        run_timeout: CliTimeoutSecs,
        budget_ms: Option<u64>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.runner.run_with_env_policy(
            spec,
            &self.config.env_policy,
            Some(run_timeout),
            budget_ms,
            None,
        )
    }

    fn execute_job(
        &mut self,
        job_id: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        rendered: RenderedCliJob,
    ) -> Option<WorkerReport<String>> {
        let first_ask = rendered.first_ask();
        let (mut done, limits) = self.run_once(job_id, deadline_epoch_ms, rendered, None)?;
        let again = first_ask.zip(done.refused.as_ref()).and_then(|(ask, no)| ask.again(no));
        if let Some(again) = again {
            (done, _) = self.run_once(job_id, deadline_epoch_ms, again, limits)?;
        }
        if let Some(diag) = done.diagnostic {
            self.failure_diagnostics.record(job_id, diag);
        }
        Some(done.report)
    }

    fn run_once(
        &mut self,
        job_id: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        rendered: RenderedCliJob,
        first: Option<CliRunLimits>,
    ) -> Option<(CompletedCliJob, Option<CliRunLimits>)> {
        let failed = |diag| Some((CompletedCliJob::failed(job_id, diag), None));
        let format = AnswerFormat { provider: self.config.provider, rule: rendered.answer_rule() };
        let prepared = prepare_cli_job(&self.config, rendered, &mut || {
            CodexSchemaTempFile::create_with_temp_id(&self.temp_id)
        });
        let (spec, schema_file) = match prepared {
            Ok(PreparedCliJob::Synthetic(outcome)) => {
                return Some((CompletedCliJob::synthetic(job_id, &outcome), None));
            }
            Ok(PreparedCliJob::Command { spec, schema_file }) => (spec, schema_file),
            Err(diag) => return failed(diag),
        };

        let limits = if let Some(first) = first {
            first.second_run(deadline_epoch_ms, &self.clock)
        } else {
            let timeout =
                effective_cli_timeout(self.config.timeout_secs, self.runner.max_timeout());
            CliRunLimits::starting_now(timeout, deadline_epoch_ms, &self.clock)
        };
        let Some(limits) = limits else {
            return failed(CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None));
        };

        let run_result = self.run_spec_with_policy(&spec, limits.timeout(), limits.budget_ms());
        let output = match run_result {
            Ok(Some(output)) => output,
            Ok(None) => {
                return failed(diagnostic_from_process_error(&ProcessError::IoFailed(
                    "process completed without captured output".to_owned(),
                )));
            }
            Err(failure) => match failure.confirm_stop() {
                Err(UnconfirmedRun { error: err, stop_handle }) => {
                    let stop = UnconfirmedCliStop::after_failed_run(
                        &err,
                        stop_handle,
                        schema_file,
                        limits.live_deadline(),
                        deadline_epoch_ms,
                        &self.clock,
                    );
                    drop(self.unconfirmed_stops.insert(job_id, stop));
                    return None;
                }
                Ok((err, _)) => return failed(diagnostic_from_process_error(&err)),
            },
        };

        let (expired, _) =
            check_deadline_expired(limits.live_deadline(), deadline_epoch_ms, &self.clock);
        let done = complete_stopped_run(job_id, format, StoppedRun::Finished(&output), expired);
        Some((done, Some(limits)))
    }

    fn poll_unconfirmed_stops(&mut self) -> Option<WorkerReport<String>> {
        let mut confirmed: Option<(JobId, WorkerReport<String>, CliFailureDiagnostic)> = None;
        for (&job_id, stop) in &mut self.unconfirmed_stops {
            if let Some((report, diag)) = stop.poll_confirmed(job_id) {
                confirmed = Some((job_id, report, diag));
                break;
            }
        }
        let (job_id, report, diag) = confirmed?;
        drop(self.unconfirmed_stops.remove(&job_id));
        self.failure_diagnostics.record(job_id, diag);
        Some(report)
    }
    fn poll_next_report_raw(&mut self) -> Option<WorkerReport<String>>
    where
        C: ClockPort,
    {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }
        if let Some(report) = self.poll_unconfirmed_stops() {
            return Some(report);
        }

        let entry = self.pending.pop_front()?;
        if let Some(signal) = entry.cancel_signal {
            self.failure_diagnostics.record(
                entry.job_id,
                CliFailureDiagnostic::from_kind(CliFailureKind::Cancelled, None),
            );
            return match signal {
                CancelSignal::Requested(cancel_event) => {
                    self.reports.push_back(WorkerReport::Failed {
                        job: entry.job_id,
                        reason: FailureKind::Cancelled,
                    });
                    Some(WorkerReport::CancelAcknowledged { job: entry.job_id, cancel_event })
                }
                CancelSignal::FenceRetired => {
                    Some(WorkerReport::Failed { job: entry.job_id, reason: FailureKind::Cancelled })
                }
            };
        }

        self.execute_job(entry.job_id, entry.deadline_epoch_ms, entry.rendered)
    }
}

impl<R: ProcessRunner, C: ClockPort, T: TempIdPort> WorkerPort<String> for CliWorkerPort<R, C, T> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        let rendered =
            render_cli_job(&self.config, &self.catalog_ids, &self.task_router, &job, guidance);
        self.report_latch.register_job(job.job_id);
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(PendingCliJob {
            job_id: job.job_id,
            deadline_epoch_ms: job.deadline_epoch_ms,
            rendered,
            cancel_signal: None,
        });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        for entry in &mut self.pending {
            if entry.job_id == job {
                entry.cancel_signal = Some(merge_cancel_signal(entry.cancel_signal, signal));
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.report_latch.take_unacked() {
            return Some(report);
        }
        let report = self.poll_next_report_raw()?;
        Some(self.report_latch.consume_next(report))
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.report_latch.peek_unacked() {
            return Some(report);
        }
        let next = self.poll_next_report_raw()?;
        Some(self.report_latch.latch_next(next))
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        drop(self.poll_durable_report());
        self.report_latch.peek_unacked_sequenced()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.report_latch.acknowledge(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.report_latch.peek_unacked()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.report_latch.peek_unacked_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.report_latch.owns_job(job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.pending.iter().any(|entry| entry.job_id == job)
            || self.unconfirmed_stops.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.report_latch.is_unacked()
            || !self.reports.is_empty()
            || !self.pending.is_empty()
            || !self.unconfirmed_stops.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session.binding(), self.retention_state(), expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
    }

    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis> {
        if matches!(
            self.task_router.get(TaskRouteKey::new(
                target.scope,
                target.transition,
                target.capability
            )),
            Some(TaskRoute::Synthetic(_))
        ) {
            return None;
        }
        let effective = effective_cli_timeout(self.config.timeout_secs, self.runner.max_timeout());
        Some(self.clock.now_epoch_millis().saturating_add_millis(effective.as_millis()))
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.steered_producer_provenance(job, &[])
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        build_cli_producer_provenance(
            &self.config,
            &self.catalog_ids,
            &self.task_router,
            job,
            guidance,
        )
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.report_latch.restore_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}
