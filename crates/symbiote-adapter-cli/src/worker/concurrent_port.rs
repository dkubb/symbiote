//! Concurrent `ConcurrentCliWorkerPort` execution and `WorkerPort` implementation.

use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::PatternId;
use symbiote_context::Context;
use symbiote_kernel::JobId;
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, JobReportCursor,
    JobReportSeq, OrderedWorkerPort, ProducerProvenance, SequencedWorkerReport, SessionBinding,
    SteeringGuidance, TempIdPort, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
    WorkerRetentionState, WorkerSessionContextSlot, WorkerSessionError, ownership_among,
    retention_of, verify_worker_session_binding,
};

use super::diagnostics::{
    CliFailureDiagnostic, CliFailureKind, CompletedTelemetryCache, FailureDiagnosticCache,
    WorkerProgressTelemetry, diagnostic_from_process_error,
};
use super::live_process::{
    CompletedCliJob, InFlightCliJob, LiveProcess, LiveProcessState, MAX_STOPPING_KILL_ATTEMPTS,
    SecondAsk, StopReason,
};
use super::prepare::{
    AnswerFormat, FirstAsk, PreparedCliJob, RenderedCliJob, build_cli_producer_provenance,
    effective_cli_timeout, enqueue_completed_cli_job, prepare_cli_job, render_cli_job,
};
use super::schema_temp::CodexSchemaTempFile;
use super::{
    CliReportLatch, ConcurrentCliWorkerPort, OrderedConcurrentCliWorkerPort, UnconfirmedCliStop,
    UnconfirmedStop,
};
use crate::answer_rule::AnswerRule;
use crate::provider::CliProviderConfig;
use crate::routing::{CapabilityTaskRouter, TaskRoute, TaskRouteKey};
use crate::run_limits::CliRunLimits;
use crate::runner::{ProcessSpawner, SpawnedProcess, UnconfirmedRun};

impl<S: ProcessSpawner, C, T> ConcurrentCliWorkerPort<S, C, T> {
    /// Construct a [`ConcurrentCliWorkerPort`] with explicit [`ClockPort`] and
    /// [`TempIdPort`] seams.
    #[must_use]
    pub const fn with_clock_and_temp_id(
        config: CliProviderConfig,
        spawner: S,
        clock: C,
        temp_id: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            spawner,
            clock,
            temp_id,
            catalog_ids,
            task_router: CapabilityTaskRouter::new(),
            session: WorkerSessionContextSlot::new(),
            in_flight: BTreeMap::new(),
            reports: VecDeque::new(),
            report_latch: CliReportLatch::new(),
            failure_diagnostics: FailureDiagnosticCache::new(),
            completed_telemetry: CompletedTelemetryCache::new(),
        }
    }

    /// Wrap this [`ConcurrentCliWorkerPort`] in an [`OrderedWorkerPort`] enforcing
    /// monotonic per-job report delivery.
    #[inline]
    #[must_use]
    pub const fn into_ordered(self) -> OrderedConcurrentCliWorkerPort<S, C, T> {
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

    /// Borrow the injected [`ProcessSpawner`].
    #[inline]
    #[must_use]
    pub const fn spawner(&self) -> &S {
        &self.spawner
    }

    /// Mutably borrow the injected [`ProcessSpawner`].
    #[inline]
    #[must_use]
    pub const fn spawner_mut(&mut self) -> &mut S {
        &mut self.spawner
    }

    /// Return the registered `PatternId` list advertised in rendered instructions.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in the prompts of jobs dispatched
    /// from now on.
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

    /// Return the count of currently active in-flight `Job`s.
    #[inline]
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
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
        self.in_flight.get(&job).and_then(InFlightCliJob::held_diagnostic)
    }

    /// Return a stop only after all retries failed. Reading it never signals or polls the child.
    #[must_use]
    pub fn unconfirmed_stop(&self, job: JobId) -> Option<UnconfirmedStop<'_>> {
        let InFlightCliJob::Process(LiveProcess {
            state: LiveProcessState::UnconfirmedStop { reason, last_error },
            handle,
            ..
        }) = self.in_flight.get(&job)?
        else {
            return None;
        };
        Some(UnconfirmedStop {
            reason: reason.diagnostic(),
            last_error: last_error.summary(),
            answer_held: handle.is_awaiting_post_exit_confirmation(),
        })
    }

    /// Record an explicit liveness progress heartbeat for an in-flight `Job`
    /// using the injected [`ClockPort`].
    ///
    /// Returns `true` when `job` is an active running child process whose
    /// last-activity timestamp was refreshed.
    pub fn record_job_heartbeat(&mut self, job: JobId) -> bool
    where
        C: ClockPort,
    {
        let Some(InFlightCliJob::Process(live)) = self.in_flight.get_mut(&job) else {
            return false;
        };
        if !matches!(live.state, LiveProcessState::Running) {
            return false;
        }
        live.record_heartbeat(&self.clock);
        true
    }

    /// Return live [`WorkerProgressTelemetry`] snapshots for every active
    /// process-backed in-flight `Job`, sorted deterministically by `JobId`.
    #[must_use]
    pub fn active_job_telemetry(&self) -> Vec<WorkerProgressTelemetry>
    where
        C: ClockPort,
    {
        self.in_flight
            .iter()
            .filter_map(|(&job_id, entry)| match entry {
                InFlightCliJob::Process(live) => Some(live.telemetry_snapshot(job_id, &self.clock)),
                InFlightCliJob::UnconfirmedInitStop(_) | InFlightCliJob::Synthetic(_) => None,
            })
            .collect()
    }

    /// Return the final [`WorkerProgressTelemetry`] recorded when `job`
    /// finished executing, if available.
    #[inline]
    #[must_use]
    pub fn completed_job_telemetry(&self, job: JobId) -> Option<WorkerProgressTelemetry> {
        self.completed_telemetry.get(job)
    }

    fn build_live_process(
        &self,
        handle: S::Handle,
        limits: CliRunLimits,
        deadline_epoch_ms: Option<EpochMillis>,
        answer_rule: AnswerRule,
        first_ask: Option<FirstAsk>,
        schema_file: Option<Box<dyn core::any::Any + Send>>,
    ) -> LiveProcess<S::Handle> {
        LiveProcess {
            handle,
            state: LiveProcessState::Running,
            started_at: limits.started_at(),
            last_activity_at: limits.started_at(),
            last_observed_bytes: 0,
            liveness_timeout: self.config.liveness_timeout_secs,
            deadline: limits.live_deadline(),
            deadline_epoch_ms,
            limits,
            answer_rule,
            first_ask,
            _schema_file: schema_file,
        }
    }

    fn enqueue_completed_job(&mut self, done: CompletedCliJob) {
        enqueue_completed_cli_job(
            &mut self.failure_diagnostics,
            &mut self.completed_telemetry,
            &mut self.reports,
            done,
        );
    }

    fn start(
        &mut self,
        rendered: RenderedCliJob,
        first_ask: Option<FirstAsk>,
        deadline_epoch_ms: Option<EpochMillis>,
        first: Option<CliRunLimits>,
    ) -> Result<InFlightCliJob<S::Handle>, CliFailureDiagnostic>
    where
        C: ClockPort,
        T: TempIdPort,
    {
        let answer_rule = rendered.answer_rule();
        let prepared = prepare_cli_job(&self.config, rendered, &mut || {
            CodexSchemaTempFile::create_with_temp_id(&self.temp_id)
        })?;
        let (spec, schema_file) = match prepared {
            PreparedCliJob::Synthetic(outcome) => return Ok(InFlightCliJob::Synthetic(outcome)),
            PreparedCliJob::Command { spec, schema_file } => (spec, schema_file),
        };
        let limits = if let Some(first) = first {
            first.second_run(deadline_epoch_ms, &self.clock)
        } else {
            let timeout =
                effective_cli_timeout(self.config.timeout_secs, self.spawner.max_timeout());
            CliRunLimits::starting_now(timeout, deadline_epoch_ms, &self.clock)
        };
        let limits = limits
            .ok_or_else(|| CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None))?;

        let spawn_result = self.spawner.spawn_with_env_policy(
            &spec,
            &self.config.env_policy,
            Some(limits.timeout()),
            limits.budget_ms(),
        );
        match spawn_result {
            Ok(mut handle) => {
                let retained_schema =
                    schema_file.and_then(|file| handle.retain_resource(Box::new(file)));
                Ok(InFlightCliJob::Process(self.build_live_process(
                    handle,
                    limits,
                    deadline_epoch_ms,
                    answer_rule,
                    first_ask,
                    retained_schema,
                )))
            }
            Err(failure) => match failure.confirm_stop() {
                Err(UnconfirmedRun { error: err, stop_handle }) => {
                    Ok(InFlightCliJob::UnconfirmedInitStop(UnconfirmedCliStop::after_failed_run(
                        &err,
                        stop_handle,
                        schema_file,
                        limits.live_deadline(),
                        deadline_epoch_ms,
                        &self.clock,
                    )))
                }
                Ok((err, _)) => Err(diagnostic_from_process_error(&err)),
            },
        }
    }

    fn start_second_ask(
        &mut self,
        second: SecondAsk,
    ) -> Result<InFlightCliJob<S::Handle>, CliFailureDiagnostic>
    where
        C: ClockPort,
        T: TempIdPort,
    {
        let mut job =
            self.start(second.rendered, None, second.deadline_epoch_ms, Some(second.first_limits))?;
        if let InFlightCliJob::Process(live) = &mut job {
            live.started_at = second.first_started_at;
        }
        Ok(job)
    }

    fn poll_next_report_raw(&mut self) -> Option<WorkerReport<String>>
    where
        C: ClockPort,
        T: TempIdPort,
    {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let mut completed: Option<(JobId, CompletedCliJob)> = None;
        for (&job_id, in_flight_job) in &mut self.in_flight {
            let maybe_done = match in_flight_job {
                InFlightCliJob::Synthetic(outcome) => {
                    Some(CompletedCliJob::synthetic(job_id, outcome))
                }
                InFlightCliJob::Process(live) => {
                    let format = AnswerFormat {
                        provider: self.config.provider,
                        rule: live.answer_rule,
                        mode: self.config.execution_mode,
                    };
                    live.poll_step(job_id, format, &self.clock)
                }
                InFlightCliJob::UnconfirmedInitStop(stop) => stop.poll_confirmed().map(|reason| {
                    reason.into_confirmed_completion(job_id, Some(self.config.execution_mode))
                }),
            };
            if let Some(done) = maybe_done {
                completed = Some((job_id, done));
                break;
            }
        }

        let (job_id, mut done) = completed?;
        let second = match (self.in_flight.remove(&job_id), done.refused.as_ref()) {
            (Some(InFlightCliJob::Process(live)), Some(refused)) => {
                live.into_second_ask(&self.config, refused)
            }
            _ => None,
        };
        if let Some(second) = second {
            match self.start_second_ask(second) {
                Ok(job) => {
                    drop(self.in_flight.insert(job_id, job));
                    return None;
                }
                Err(diag) => {
                    let telemetry = done.telemetry;
                    done = CompletedCliJob { telemetry, ..CompletedCliJob::failed(job_id, diag) };
                }
            }
        }
        self.enqueue_completed_job(done);
        self.reports.pop_front()
    }

    fn held_jobs(&self) -> impl Iterator<Item = JobId> + '_ {
        self.report_latch
            .unacked_job()
            .into_iter()
            .chain(self.reports.iter().map(WorkerReport::job_id))
            .chain(self.in_flight.keys().copied())
    }
}

impl<S: ProcessSpawner, C: ClockPort, T: TempIdPort> WorkerPort<String>
    for ConcurrentCliWorkerPort<S, C, T>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        if self.in_flight.contains_key(&job.job_id) {
            return Err(WorkerError::DispatchRejected(format!(
                "job {} is already in flight",
                job.job_id
            )));
        }

        self.report_latch.register_job(job.job_id);
        let rendered =
            render_cli_job(&self.config, &self.catalog_ids, &self.task_router, &job, guidance);
        let first_ask = rendered.first_ask();
        match self.start(rendered, first_ask, job.deadline_epoch_ms, None) {
            Ok(in_flight_job) => {
                self.reports.push_back(WorkerReport::Started { job: job.job_id });
                drop(self.in_flight.insert(job.job_id, in_flight_job));
            }
            Err(diag) => self.enqueue_completed_job(CompletedCliJob::failed(job.job_id, diag)),
        }
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        let Some(in_flight_job) = self.in_flight.get_mut(&job) else {
            return;
        };
        let done = match in_flight_job {
            InFlightCliJob::UnconfirmedInitStop(stop) => {
                stop.reason.merge_cancel(signal);
                return;
            }
            InFlightCliJob::Synthetic(_) => {
                StopReason::Cancelled(signal).into_confirmed_completion(job, None)
            }
            InFlightCliJob::Process(live) => {
                let (effective_signal, output) = match live.state {
                    LiveProcessState::Stopping {
                        reason: StopReason::Cancelled(ref mut held),
                        ref mut attempts_remaining,
                    } => {
                        *held = held.merge(signal);
                        let merged = *held;
                        match LiveProcess::kill_and_take_output(&mut live.handle) {
                            Ok(output) => (merged, output),
                            Err(error) => {
                                live.state = LiveProcessState::after_failed_stop(
                                    StopReason::Cancelled(merged),
                                    *attempts_remaining,
                                    &error,
                                );
                                return;
                            }
                        }
                    }
                    LiveProcessState::Stopping { ref mut reason, .. }
                    | LiveProcessState::UnconfirmedStop { ref mut reason, .. } => {
                        reason.merge_cancel(signal);
                        return;
                    }
                    LiveProcessState::Running => {
                        let Ok(output) = LiveProcess::kill_and_take_output(&mut live.handle) else {
                            live.state = LiveProcessState::Stopping {
                                reason: StopReason::Cancelled(signal),
                                attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                            };
                            return;
                        };
                        (signal, output)
                    }
                };
                let format = AnswerFormat {
                    provider: self.config.provider,
                    rule: live.answer_rule,
                    mode: self.config.execution_mode,
                };
                let (completed, completed_at) =
                    LiveProcess::<S::Handle>::complete_after_confirmed_stop(
                        job,
                        format,
                        &StopReason::Cancelled(effective_signal),
                        output.as_ref(),
                        &self.clock,
                        live.deadline,
                        live.deadline_epoch_ms,
                    );
                live.with_telemetry_at(job, completed_at, completed)
            }
        };
        drop(self.in_flight.remove(&job));
        self.enqueue_completed_job(done);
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
        ownership_among(&mut self.held_jobs(), job)
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        retention_of(&mut self.held_jobs())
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
        let effective = effective_cli_timeout(self.config.timeout_secs, self.spawner.max_timeout());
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

#[cfg(test)]
#[path = "../../tests/unit/worker_concurrent_port.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/worker_concurrent_port.rs"]
mod proptests;
