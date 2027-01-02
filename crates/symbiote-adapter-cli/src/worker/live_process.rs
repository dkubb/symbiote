//! Non-blocking in-flight process state machine, liveness/deadline tracking, and second-ask handling.

use symbiote_kernel::{JobId, RetrySafetyEvidence, RetryWitnessId};
use symbiote_runtime::{CancelSignal, ClockPort, EpochMillis, MonotonicInstant, WorkerReport};

use super::UnconfirmedCliStop;
use super::diagnostics::{
    CliFailureDiagnostic, CliFailureKind, WorkerProgressTelemetry, diagnostic_from_process_error,
    make_summary_detail,
};
use super::prepare::{
    AnswerFormat, FirstAsk, RenderedCliJob, synthetic_report, translate_cli_output,
};
use crate::answer_rule::{AnswerRule, RefusedAnswer};
use crate::provider::CliExecutionMode;
use crate::routing::SyntheticOutcome;
use crate::run_limits::CliRunLimits;
use crate::run_verdict::{RunVerdict, StoppedRun};
use crate::runner::{
    LivenessTimeoutSecs, ProcessError, ProcessOutput, ProcessStopStatus, SpawnedProcess,
};

/// Number of kill retries before the worker only polls for confirmation.
pub const MAX_STOPPING_KILL_ATTEMPTS: u16 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StopReason {
    Cancelled(CancelSignal),
    TimedOut,
    LivenessTimedOut { timeout: LivenessTimeoutSecs },
    PollFailure(CliFailureDiagnostic),
}

impl StopReason {
    /// Return how a run ended that was stopped for this reason, and that may have left `output`.
    pub(super) const fn stopped_run<'a>(
        &'a self,
        output: Option<&'a ProcessOutput>,
    ) -> StoppedRun<&'a ProcessOutput, &'a Self> {
        match (self, output) {
            (Self::Cancelled(_), Some(output)) => StoppedRun::Finished(output),
            (Self::Cancelled(_), None) => StoppedRun::Cancelled(self),
            (Self::TimedOut | Self::LivenessTimedOut { .. } | Self::PollFailure(_), _) => {
                StoppedRun::Failed(self)
            }
        }
    }

    /// Return what to say about a `Job` that is stopped for this reason.
    pub(super) fn diagnostic(&self) -> CliFailureDiagnostic {
        match self {
            Self::Cancelled(_) => CliFailureDiagnostic::from_kind(CliFailureKind::Cancelled, None),
            Self::TimedOut => CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None),
            Self::LivenessTimedOut { timeout } => {
                let detail = make_summary_detail(&format!(
                    "local CLI subprocess produced no activity for {}s",
                    timeout.as_u16()
                ));
                CliFailureDiagnostic::from_kind(CliFailureKind::LivenessTimedOut, detail)
            }
            Self::PollFailure(diag) => diag.clone(),
        }
    }

    pub(super) const fn merge_cancel(&mut self, signal: CancelSignal) {
        if let Self::Cancelled(held) = self {
            *held = held.merge(signal);
        }
    }

    pub(super) fn into_confirmed_completion(
        self,
        job_id: JobId,
        mode: Option<CliExecutionMode>,
    ) -> CompletedCliJob {
        let diagnostic = self.diagnostic();
        let failed = WorkerReport::Failed { job: job_id, reason: diagnostic.reason() };
        let (report, follow_up) = match self {
            Self::Cancelled(CancelSignal::Interrupted) => {
                return CompletedCliJob::interrupted(job_id, mode);
            }
            Self::Cancelled(CancelSignal::Requested(cancel_event)) => {
                (WorkerReport::CancelAcknowledged { job: job_id, cancel_event }, Some(failed))
            }
            Self::Cancelled(CancelSignal::FenceRetired)
            | Self::TimedOut
            | Self::LivenessTimedOut { .. }
            | Self::PollFailure(_) => (failed, None),
        };
        CompletedCliJob {
            job_id,
            report,
            follow_up,
            diagnostic: Some(diagnostic),
            telemetry: None,
            refused: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LiveProcessState {
    Running,
    Stopping { reason: StopReason, attempts_remaining: u16 },
    UnconfirmedStop { reason: StopReason, last_error: CliFailureDiagnostic },
}

impl LiveProcessState {
    pub(super) fn after_failed_stop(
        reason: StopReason,
        attempts_remaining: u16,
        error: &ProcessError,
    ) -> Self {
        let attempts_remaining = attempts_remaining.saturating_sub(1);
        if attempts_remaining == 0 {
            Self::UnconfirmedStop { reason, last_error: super::diagnostics::stop_diagnostic(error) }
        } else {
            Self::Stopping { reason, attempts_remaining }
        }
    }
}

#[derive(Debug)]
pub(super) struct CompletedCliJob {
    pub(super) job_id: JobId,
    pub(super) report: WorkerReport<String>,
    pub(super) follow_up: Option<WorkerReport<String>>,
    pub(super) diagnostic: Option<CliFailureDiagnostic>,
    pub(super) telemetry: Option<WorkerProgressTelemetry>,
    pub(super) refused: Option<RefusedAnswer>,
}

impl CompletedCliJob {
    /// Synthetic Jobs have no execution mode. Their recovery supplies its own evidence.
    pub(super) fn interrupted(job: JobId, mode: Option<CliExecutionMode>) -> Self {
        let follow_up =
            (mode == Some(CliExecutionMode::ReadOnly)).then(|| WorkerReport::RetryEvidence {
                job,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::from(job)),
            });
        Self {
            job_id: job,
            report: WorkerReport::InDoubt { job },
            follow_up,
            diagnostic: None,
            telemetry: None,
            refused: None,
        }
    }

    pub(super) fn synthetic(job_id: JobId, outcome: &SyntheticOutcome) -> Self {
        Self {
            job_id,
            report: synthetic_report(job_id, outcome),
            follow_up: None,
            diagnostic: None,
            telemetry: None,
            refused: None,
        }
    }

    pub(super) const fn failed(job_id: JobId, diagnostic: CliFailureDiagnostic) -> Self {
        Self {
            job_id,
            report: WorkerReport::Failed { job: job_id, reason: diagnostic.reason() },
            follow_up: None,
            diagnostic: Some(diagnostic),
            telemetry: None,
            refused: None,
        }
    }
}

pub(super) fn record_observed_bytes(
    observed: u64,
    last_observed_bytes: &mut u64,
    now: MonotonicInstant,
    last_activity_at: &mut MonotonicInstant,
) {
    if observed > *last_observed_bytes {
        *last_observed_bytes = observed;
        *last_activity_at = now;
    }
}

pub(super) fn update_activity_and_check_liveness(
    observed: u64,
    last_observed_bytes: &mut u64,
    poll_now: MonotonicInstant,
    last_activity_at: &mut MonotonicInstant,
    liveness_timeout: Option<LivenessTimeoutSecs>,
    awaiting_post_exit_confirmation: bool,
) -> Option<StopReason> {
    record_observed_bytes(observed, last_observed_bytes, poll_now, last_activity_at);
    if awaiting_post_exit_confirmation {
        return None;
    }
    let timeout = liveness_timeout?;
    let idle_ms = poll_now.saturating_duration_since(*last_activity_at);
    (idle_ms >= timeout.as_millis()).then_some(StopReason::LivenessTimedOut { timeout })
}

pub(super) fn check_deadline_expired(
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
    clock: &dyn ClockPort,
) -> (bool, MonotonicInstant) {
    let now = clock.now();
    let expired = now.has_reached(deadline)
        || deadline_epoch_ms
            .is_some_and(|epoch_deadline| clock.now_epoch_millis().has_reached(epoch_deadline));
    (expired, now)
}

pub(super) fn build_telemetry_snapshot(
    job_id: JobId,
    started_at: MonotonicInstant,
    last_activity_at: MonotonicInstant,
    last_observed_bytes: u64,
    handle_bytes: u64,
    now: MonotonicInstant,
) -> WorkerProgressTelemetry {
    WorkerProgressTelemetry {
        job_id,
        elapsed_ms: now.saturating_duration_since(started_at),
        bytes_observed: last_observed_bytes.max(handle_bytes),
        idle_ms: now.saturating_duration_since(last_activity_at),
    }
}

/// Build the report of a run that left nothing running.
pub(super) fn complete_stopped_run(
    job_id: JobId,
    format: AnswerFormat,
    run: StoppedRun<&ProcessOutput, &StopReason>,
    time_limit_reached: bool,
) -> CompletedCliJob {
    match run.verdict(time_limit_reached) {
        RunVerdict::Result(output) => translate_cli_output(format, job_id, output),
        RunVerdict::TimedOut => {
            StopReason::TimedOut.into_confirmed_completion(job_id, Some(format.mode))
        }
        RunVerdict::StoppedFor(reason) => {
            reason.clone().into_confirmed_completion(job_id, Some(format.mode))
        }
    }
}

pub(super) fn finish_running_exit(
    job_id: JobId,
    format: AnswerFormat,
    output: &ProcessOutput,
    after_expired: bool,
    finish_now: MonotonicInstant,
    last_observed_bytes: &mut u64,
    last_activity_at: &mut MonotonicInstant,
) -> CompletedCliJob {
    let output_bytes =
        u64::try_from(output.stdout.len().saturating_add(output.stderr.len())).unwrap_or(u64::MAX);
    record_observed_bytes(output_bytes, last_observed_bytes, finish_now, last_activity_at);
    complete_stopped_run(job_id, format, StoppedRun::Finished(output), after_expired)
}

pub(super) fn finish_running_poll_error(
    job_id: JobId,
    err: &ProcessError,
    kill_succeeded: bool,
) -> Result<CompletedCliJob, StopReason> {
    let is_timeout = matches!(err, ProcessError::TimedOut { .. });
    let diag = diagnostic_from_process_error(err);
    if kill_succeeded {
        Ok(CompletedCliJob::failed(job_id, diag))
    } else if is_timeout {
        Err(StopReason::TimedOut)
    } else {
        Err(StopReason::PollFailure(diag))
    }
}

#[derive(Debug)]
pub(super) struct LiveProcess<H> {
    pub(super) handle: H,
    pub(super) state: LiveProcessState,
    pub(super) started_at: MonotonicInstant,
    pub(super) last_activity_at: MonotonicInstant,
    pub(super) last_observed_bytes: u64,
    pub(super) liveness_timeout: Option<LivenessTimeoutSecs>,
    pub(super) deadline: MonotonicInstant,
    pub(super) deadline_epoch_ms: Option<EpochMillis>,
    pub(super) limits: CliRunLimits,
    pub(super) answer_rule: AnswerRule,
    pub(super) first_ask: Option<FirstAsk>,
    pub(super) _schema_file: Option<Box<dyn core::any::Any + Send>>,
}

/// Parameters for a one-time correction retry carried over from the first attempt.
pub(super) struct SecondAsk {
    pub(super) rendered: RenderedCliJob,
    pub(super) first_limits: CliRunLimits,
    pub(super) first_started_at: MonotonicInstant,
    pub(super) deadline_epoch_ms: Option<EpochMillis>,
}

impl<H> LiveProcess<H> {
    /// Return a second ask after `refused` only when this process was still running its first attempt.
    pub(super) fn into_second_ask(
        self,
        config: &crate::provider::CliProviderConfig,
        refused: &RefusedAnswer,
    ) -> Option<SecondAsk> {
        let LiveProcessState::Running = self.state else {
            return None;
        };
        Some(SecondAsk {
            rendered: self.first_ask?.again(config, refused)?,
            first_limits: self.limits,
            first_started_at: self.started_at,
            deadline_epoch_ms: self.deadline_epoch_ms,
        })
    }
}

impl<H: SpawnedProcess> LiveProcess<H> {
    /// Stop the run, and return the output if it had already finished.
    pub(super) fn kill_and_take_output(
        handle: &mut H,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        handle.kill()?;
        Ok(handle.poll_stop_status().into_output())
    }

    pub(super) fn check_expired<C: ClockPort>(
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &C,
    ) -> (bool, MonotonicInstant) {
        check_deadline_expired(deadline, deadline_epoch_ms, clock)
    }

    pub(super) fn record_heartbeat<C: ClockPort>(&mut self, clock: &C) {
        self.last_activity_at = clock.now();
    }

    pub(super) fn telemetry_snapshot_at(
        &self,
        job_id: JobId,
        now: MonotonicInstant,
    ) -> WorkerProgressTelemetry {
        build_telemetry_snapshot(
            job_id,
            self.started_at,
            self.last_activity_at,
            self.last_observed_bytes,
            self.handle.observed_output_bytes(),
            now,
        )
    }

    pub(super) fn telemetry_snapshot<C: ClockPort>(
        &self,
        job_id: JobId,
        clock: &C,
    ) -> WorkerProgressTelemetry {
        self.telemetry_snapshot_at(job_id, clock.now())
    }

    pub(super) fn with_telemetry_at(
        &self,
        job_id: JobId,
        now: MonotonicInstant,
        mut completed: CompletedCliJob,
    ) -> CompletedCliJob {
        completed.telemetry = Some(self.telemetry_snapshot_at(job_id, now));
        completed
    }

    pub(super) fn poll_step<C: ClockPort>(
        &mut self,
        job_id: JobId,
        format: AnswerFormat,
        clock: &C,
    ) -> Option<CompletedCliJob> {
        let outcome = match &mut self.state {
            LiveProcessState::Running => self.poll_running(job_id, format, clock),
            LiveProcessState::Stopping { reason, attempts_remaining } => {
                let output = match Self::poll_stopping(&mut self.handle) {
                    Ok(output) => output,
                    Err(error) => {
                        self.state = LiveProcessState::after_failed_stop(
                            reason.clone(),
                            *attempts_remaining,
                            &error,
                        );
                        return None;
                    }
                };
                Some(Self::complete_after_confirmed_stop(
                    job_id,
                    format,
                    reason,
                    output.as_ref(),
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ))
            }
            LiveProcessState::UnconfirmedStop { reason, .. } => Self::poll_unconfirmed_stop(
                &mut self.handle,
                job_id,
                format,
                reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            ),
        };
        outcome.map(|(done, completed_at)| self.with_telemetry_at(job_id, completed_at, done))
    }

    pub(super) fn poll_running<C: ClockPort>(
        &mut self,
        job_id: JobId,
        format: AnswerFormat,
        clock: &C,
    ) -> Option<(CompletedCliJob, MonotonicInstant)> {
        let (expired, poll_now) = Self::check_expired(self.deadline, self.deadline_epoch_ms, clock);
        if expired {
            if self.handle.kill().is_ok() {
                return Some((
                    StopReason::TimedOut.into_confirmed_completion(job_id, Some(format.mode)),
                    poll_now,
                ));
            }
            self.state = LiveProcessState::Stopping {
                reason: StopReason::TimedOut,
                attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
            };
            return None;
        }

        match self.handle.try_wait() {
            Ok(Some(output)) => {
                let (after_expired, finish_now) =
                    Self::check_expired(self.deadline, self.deadline_epoch_ms, clock);
                let completed = finish_running_exit(
                    job_id,
                    format,
                    &output,
                    after_expired,
                    finish_now,
                    &mut self.last_observed_bytes,
                    &mut self.last_activity_at,
                );
                Some((completed, finish_now))
            }
            Ok(None) => {
                let observed = self.handle.observed_output_bytes();
                let awaiting_post_exit = self.handle.is_awaiting_post_exit_confirmation();
                if let Some(reason) = update_activity_and_check_liveness(
                    observed,
                    &mut self.last_observed_bytes,
                    poll_now,
                    &mut self.last_activity_at,
                    self.liveness_timeout,
                    awaiting_post_exit,
                ) {
                    if self.handle.kill().is_ok() {
                        return Some((
                            reason.into_confirmed_completion(job_id, Some(format.mode)),
                            poll_now,
                        ));
                    }
                    self.state = LiveProcessState::Stopping {
                        reason,
                        attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                    };
                }
                None
            }
            Err(err) => {
                let kill_ok = self.handle.kill().is_ok();
                match finish_running_poll_error(job_id, &err, kill_ok) {
                    Ok(completed) => Some((completed, poll_now)),
                    Err(stop_reason) => {
                        self.state = LiveProcessState::Stopping {
                            reason: stop_reason,
                            attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                        };
                        None
                    }
                }
            }
        }
    }

    fn poll_stopping(handle: &mut H) -> Result<Option<ProcessOutput>, ProcessError> {
        Self::kill_and_take_output(handle).or_else(|error| match handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => Ok(Some(output)),
            ProcessStopStatus::ConfirmedStopped(_) => Ok(None),
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => Err(error),
        })
    }

    pub(super) fn poll_unconfirmed_stop<C: ClockPort>(
        handle: &mut H,
        job_id: JobId,
        format: AnswerFormat,
        reason: &StopReason,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> Option<(CompletedCliJob, MonotonicInstant)> {
        match handle.poll_stop_status_after_kill_exhaustion() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => {
                Some(Self::complete_after_confirmed_stop(
                    job_id,
                    format,
                    reason,
                    Some(&output),
                    clock,
                    deadline,
                    deadline_epoch_ms,
                ))
            }
            ProcessStopStatus::ConfirmedStopped(_) => Some(Self::complete_after_confirmed_stop(
                job_id,
                format,
                reason,
                None,
                clock,
                deadline,
                deadline_epoch_ms,
            )),
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => None,
        }
    }

    pub(super) fn complete_after_confirmed_stop<C: ClockPort>(
        job_id: JobId,
        format: AnswerFormat,
        reason: &StopReason,
        output: Option<&ProcessOutput>,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> (CompletedCliJob, MonotonicInstant) {
        let run = reason.stopped_run(output);
        // A failure stands at any time, so the time limits are not read for it.
        let (expired, now) = match run {
            StoppedRun::Failed(_) => (false, clock.now()),
            StoppedRun::Finished(_) | StoppedRun::Cancelled(_) => {
                Self::check_expired(deadline, deadline_epoch_ms, clock)
            }
        };
        let done = complete_stopped_run(job_id, format, run, expired);
        if matches!(reason, StopReason::Cancelled(CancelSignal::Interrupted))
            && !expired
            && matches!(done.report, WorkerReport::Failed { .. })
        {
            return (CompletedCliJob::interrupted(job_id, Some(format.mode)), now);
        }
        (done, now)
    }
}

#[derive(Debug)]
pub(super) enum InFlightCliJob<H> {
    Process(LiveProcess<H>),
    UnconfirmedInitStop(UnconfirmedCliStop),
    Synthetic(SyntheticOutcome),
}

impl<H> InFlightCliJob<H> {
    /// Return why the `Job` failed, if it is held only until its stop is confirmed.
    pub(super) fn held_diagnostic(&self) -> Option<CliFailureDiagnostic> {
        match self {
            Self::UnconfirmedInitStop(stop) => Some(stop.reason.diagnostic()),
            Self::Process(live) => match &live.state {
                LiveProcessState::Stopping { reason, .. }
                | LiveProcessState::UnconfirmedStop { reason, .. } => Some(reason.diagnostic()),
                LiveProcessState::Running => None,
            },
            Self::Synthetic(_) => None,
        }
    }
}
