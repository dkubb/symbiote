//! Retry failed plan steps in this run and restore replacements on resume.

use std::collections::BTreeMap;
use std::collections::btree_map::OccupiedEntry;

use symbiote_adapter_cli::{CapabilityTaskRouter, CliFailureClass, ProcessSpawner, TaskRouteKey};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    ExecutionView, Fact, FailureKind, JobId, JobRecord, ROOT_SCOPE_ID, SessionId,
};
use symbiote_plan::TaskId;
use symbiote_runtime::{ClockPort, EventLogStore, MonotonicInstant, TempIdPort};

use super::execution::{LoopMode, PlanCoordinator, PlanLoopParams, TelemetryEmissionTracker};
use super::ndjson::{default_failure_summary, plan_fact_progress_json};
use super::routing::{
    checked_prompt_text, insert_plan_route, render_task_instructions, task_route,
};
use super::types::CompiledStepSummary;
use crate::format::CliOutputFormatVersion;
use crate::session::AppError;

/// The pause after the first and after the second failure of a step.
const RETRY_DELAYS_MS: [u64; 2] = [30_000, 120_000];

/// Independent of the work and verification steps unrolled by the plan compiler.
const MAX_FAILED_TRIES: usize = RETRY_DELAYS_MS.len() + 1;

/// The coordinator can reject a report for a different reason, for example
/// when the context is full. Only the accepted failure can authorize a retry.
/// The durable report metadata in `failed_steps` also rules out "not done".
pub(super) fn transient(class: CliFailureClass, accepted: FailureKind) -> bool {
    if class.failure_kind() != accepted {
        return false;
    }
    match class {
        CliFailureClass::ProcessExit
        | CliFailureClass::ProviderError
        | CliFailureClass::EmptyOutput
        | CliFailureClass::MalformedOutput
        | CliFailureClass::MissingAssistantText
        | CliFailureClass::TimedOut
        | CliFailureClass::LivenessTimedOut => true,
        CliFailureClass::UnroutedJob
        | CliFailureClass::PromptTooLarge
        | CliFailureClass::SpawnFailed
        | CliFailureClass::PollFailed
        | CliFailureClass::ValidationRejected
        | CliFailureClass::Cancelled => false,
    }
}

pub(super) fn plan_step<'a>(
    record: &JobRecord,
    steps: &'a [CompiledStepSummary],
) -> Option<&'a CompiledStepSummary> {
    steps.iter().find(|step| {
        (record.scope, record.transition, record.capability)
            == (ROOT_SCOPE_ID, step.transition_id(), step.capability_id())
    })
}

pub(super) struct FailedStep<'a> {
    step: &'a CompiledStepSummary,
    task: &'a TaskId,
    job: JobId,
    event: EventId,
    reason: FailureKind,
    failures: usize,
    can_retry: bool,
}

impl FailedStep<'_> {
    const fn eligible(&self) -> bool {
        self.can_retry && self.failures < MAX_FAILED_TRIES
    }

    /// Rebuild even after a crash between replacement and dispatch. Only the
    /// route changes. The task binding and the context from dependencies stay intact.
    fn restore_prompt(&self, router: &mut CapabilityTaskRouter) -> Result<(), AppError> {
        let CompiledStepSummary::Task { task, working_dir, .. } = self.step else {
            return Ok(());
        };
        let key = TaskRouteKey::root(self.step.transition_id(), self.step.capability_id());
        render_task_instructions(task)
            .and_then(|instructions| {
                checked_prompt_text(format!(
                    "An earlier attempt failed ({}): {}. Your working directory may contain \
                     unfinished work. Inspect it and continue from where the previous worker \
                     stopped. Do not start over.\n\n{}",
                    self.reason.as_str(),
                    default_failure_summary(self.reason),
                    instructions.as_str()
                ))
            })
            .and_then(|prompt| {
                insert_plan_route(router, key, task_route(prompt, working_dir.clone()))
            })
    }
}

/// A compiled step fires once. Count its failures across replacements, keeping
/// the last one in log order. A superseded job can supply context but never a retry.
fn failed_steps<'a, S: EventLogStore>(
    view: ExecutionView<'_>,
    store: &S,
    session: SessionId,
    steps: &'a [CompiledStepSummary],
) -> impl Iterator<Item = FailedStep<'a>> + use<'a, S> {
    let active = view.session(session).filter(|s| s.status.is_active()).map(|s| s.session_id);
    let events = view.event_log().accepted().iter().filter_map(|event| {
        let Fact::JobFailed { job, reason, .. } = *event.payload() else { return None };
        let record = view.job(job).filter(|record| Some(record.session_id) == active);
        record.and_then(|record| {
            let step = plan_step(record, steps)?;
            step.task_id().map(|task| FailedStep {
                step,
                task,
                job,
                event: event.id(),
                reason,
                failures: 1,
                can_retry: record.lifecycle.can_retry(),
            })
        })
    });
    let mut failures = BTreeMap::<_, FailedStep<'_>>::new();
    for mut failure in events {
        let transition = failure.step.transition_id();
        failure.failures += failures.get(&transition).map_or(0, |prior| prior.failures);
        let _ = failures.insert(transition, failure);
    }
    failures.retain(|_, failure| {
        !store
            .accepted_report_metadata(failure.event)
            .is_some_and(|meta| meta.is_not_done(failure.job))
    });
    failures.into_values()
}

/// Only the wake time is local to this run. Until the replacement is
/// accepted the last durable event for this attempt is still `JobFailed`.
/// Equal deadlines must retain every sibling, in job order.
#[derive(Default)]
pub(super) struct RetryQueue<'a>(BTreeMap<(MonotonicInstant, JobId), FailedStep<'a>>);

impl<'a> RetryQueue<'a> {
    pub(super) fn schedule<S, C, SP, Clk, T, A>(
        &mut self,
        coord: &PlanCoordinator<S, C, SP, Clk, T, A>,
        session: SessionId,
        steps: &'a [CompiledStepSummary],
        job: JobId,
        mode: LoopMode,
    ) -> Option<String>
    where
        S: EventLogStore,
        SP: ProcessSpawner,
        Clk: ClockPort + Clone,
        T: TempIdPort,
    {
        let worker = coord.worker();
        let failure = failed_steps(coord.view(), coord.store(), session, steps)
            .find(|failure| failure.job == job)
            .filter(|failure| failure.can_retry)?;
        let diagnostic = worker.cli_inner().failure_diagnostic(job);
        let mut notice = serde_json::json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "task_id": failure.task.as_str(),
            "job_id": job.as_u64(),
            "reason": failure.reason.as_str(),
            "failure_class": diagnostic.map_or(failure.reason.as_str(), |d| d.class().as_str()),
            "diagnostic": diagnostic.map_or(default_failure_summary(failure.reason), |d| d.summary()),
        });
        let Some(&delay) = RETRY_DELAYS_MS.get(failure.failures - 1) else {
            notice["event"] = "retry_limit_reached".into();
            notice["attempts"] = failure.failures.into();
            notice["max_tries"] = MAX_FAILED_TRIES.into();
            return Some(notice.to_string());
        };
        if !transient(diagnostic?.class(), failure.reason) {
            return None;
        }
        let clock = worker.clock();
        let deadline = clock.now().saturating_add_millis(delay);
        let _ = self.0.insert((deadline, job), failure);
        // Draining leaves the retry for resume. Announce only waits this run can start.
        matches!(mode, LoopMode::Normal).then(|| {
            let until = clock.now_epoch_millis().saturating_add_millis(delay);
            notice["event"] = "retry_wait".into();
            notice["delay_ms"] = delay.into();
            notice["retry_at_epoch_ms"] = until.as_millis().into();
            notice.to_string()
        })
    }

    pub(super) fn deadline(&self) -> Option<MonotonicInstant> {
        self.0.first_key_value().map(|(&(deadline, _), _)| deadline)
    }

    pub(super) fn pop_due(&mut self, now: MonotonicInstant) -> Option<FailedStep<'a>> {
        self.0
            .first_entry()
            .filter(|entry| now.has_reached(entry.key().0))
            .map(OccupiedEntry::remove)
    }
}

pub(super) fn retry_step<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    failure: &FailedStep<'_>,
    params: &PlanLoopParams<'_>,
    telemetry: &mut TelemetryEmissionTracker,
) -> Result<String, AppError>
where
    S: EventLogStore,
    SP: ProcessSpawner,
    Clk: ClockPort + Clone,
    T: TempIdPort,
{
    failure
        .restore_prompt(coord.worker_mut().task_router_mut())
        .and_then(|()| coord.retry_job(failure.job, failure.event).map_err(AppError::from))
        .map(|accepted| {
            telemetry.observe_fact(coord.worker().clock().now(), accepted.payload(), None, None);
            let mut line = plan_fact_progress_json(&accepted, params.compiled, None, None);
            line["task_id"] = failure.task.as_str().into();
            line["reason"] = failure.reason.as_str().into();
            line["diagnostic"] = default_failure_summary(failure.reason).into();
            line["attempt"] = (failure.failures + 1).into();
            line["max_tries"] = MAX_FAILED_TRIES.into();
            line.to_string()
        })
}

pub(super) fn retry_failed_steps<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    session: SessionId,
    params: &PlanLoopParams<'_>,
    telemetry: &mut TelemetryEmissionTracker,
    progress: &mut dyn FnMut(&str),
) -> Result<(), AppError>
where
    S: EventLogStore,
    SP: ProcessSpawner,
    Clk: ClockPort + Clone,
    T: TempIdPort,
{
    failed_steps(coord.view(), coord.store(), session, params.steps).try_for_each(|failure| {
        if failure.eligible() {
            retry_step(coord, &failure, params, telemetry).map(|line| progress(&line))
        } else {
            failure.restore_prompt(coord.worker_mut().task_router_mut())
        }
    })
}

pub(super) fn limit_error(
    view: ExecutionView<'_>,
    store: &impl EventLogStore,
    session: SessionId,
    steps: &[CompiledStepSummary],
) -> Option<AppError> {
    let failure = failed_steps(view, store, session, steps)
        .find(|failure| failure.can_retry && failure.failures >= MAX_FAILED_TRIES)?;
    Some(AppError::InvalidConfig {
        field: "run-plan",
        detail: format!(
            "Task `{}` reached the retry limit of {MAX_FAILED_TRIES} attempts. Last failure: {}.",
            failure.task.as_str(),
            failure.reason.as_str()
        ),
    })
}
