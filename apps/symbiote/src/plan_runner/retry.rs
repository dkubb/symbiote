//! Restore replacement prompts and retry the failures present at resume.

use std::collections::BTreeMap;

use symbiote_adapter_cli::{CapabilityTaskRouter, ProcessSpawner, TaskRouteKey};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    ExecutionView, Fact, FailureKind, JobId, JobRecord, ROOT_SCOPE_ID, SessionId,
};
use symbiote_plan::TaskId;
use symbiote_runtime::{ClockPort, EventLogStore, TempIdPort};

use super::execution::{PlanCoordinator, PlanLoopParams};
use super::ndjson::{default_failure_summary, plan_fact_progress_json};
use super::routing::{
    checked_prompt_text, insert_plan_route, render_task_instructions, task_route,
};
use super::types::CompiledStepSummary;
use crate::session::AppError;

/// Independent of the work and verification steps unrolled by the plan compiler.
const MAX_FAILED_TRIES: usize = 3;

pub(super) fn plan_step<'a>(
    record: &JobRecord,
    steps: &'a [CompiledStepSummary],
) -> Option<&'a CompiledStepSummary> {
    steps.iter().find(|step| {
        (record.scope, record.transition, record.capability)
            == (ROOT_SCOPE_ID, step.transition_id(), step.capability_id())
    })
}

struct FailedStep<'a> {
    step: &'a CompiledStepSummary,
    task: &'a TaskId,
    job: JobId,
    event: EventId,
    reason: FailureKind,
    failures: usize,
    can_retry: bool,
}

impl FailedStep<'_> {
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

pub(super) fn retry_failed_steps<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    session: SessionId,
    params: &PlanLoopParams<'_>,
    progress: &mut dyn FnMut(&str),
) -> Result<(), AppError>
where
    S: EventLogStore,
    SP: ProcessSpawner,
    Clk: ClockPort + Clone,
    T: TempIdPort,
{
    failed_steps(coord.view(), coord.store(), session, params.steps).try_for_each(|failure| {
        failure.restore_prompt(coord.worker_mut().task_router_mut()).and_then(|()| {
            if !failure.can_retry || failure.failures >= MAX_FAILED_TRIES {
                return Ok(());
            }
            coord.retry_job(failure.job, failure.event).map_err(AppError::from).map(|accepted| {
                let mut line = plan_fact_progress_json(&accepted, params.compiled, None, None);
                line["task_id"] = failure.task.as_str().into();
                line["reason"] = failure.reason.as_str().into();
                line["diagnostic"] = default_failure_summary(failure.reason).into();
                line["attempt"] = (failure.failures + 1).into();
                line["max_tries"] = MAX_FAILED_TRIES.into();
                progress(&line.to_string());
            })
        })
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
        field: "resume",
        detail: format!(
            "Task `{}` reached the retry limit of {MAX_FAILED_TRIES} attempts. Last failure: {}.",
            failure.task.as_str(),
            failure.reason.as_str()
        ),
    })
}
