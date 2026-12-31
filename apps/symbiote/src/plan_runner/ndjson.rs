//! NDJSON progress event formatting for `symbiote run-plan`.

use serde_json::{Value, json};
use symbiote_adapter_cli::{
    CliFailureDiagnostic, ContainmentTier, ExitCode, ProcessExit, WorkerProgressTelemetry,
};
use symbiote_adapter_llm::{CostMicros, TokenUsage};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{Fact, FailureKind, JobId, RevisionId, ScopeInstanceId, SessionId};
use symbiote_petri::TransitionId;
use symbiote_plan::{BoundTask, CompiledPlan, PlanStepKind, TaskAttempt, TaskBinding, TaskId};
use symbiote_runtime::ReportDropCause;
use symbiote_runtime::{CoordinatorSteeringState, SteeringGuidance};

use crate::cli::TaskTimeout;
use crate::format::CliOutputFormatVersion;
use crate::session::{HaltKind, InterruptResumability};

use super::gate_worker::StopNotice;
use super::routing::compiled_binding_for_job;
use super::types::InDoubtJobList;

pub(super) const fn default_failure_summary(reason: FailureKind) -> &'static str {
    match reason {
        FailureKind::CapabilityError => "target capability returned a runtime error",
        FailureKind::ValidationRejected => "job rejected by validation rules",
        FailureKind::TimedOut => "execution exceeded timeout bound",
        FailureKind::Cancelled => "execution terminated due to cancellation",
    }
}

fn format_job_created_json(
    event_id: &str,
    depth: u32,
    compiled: &CompiledPlan,
    scope: symbiote_kernel::ScopeInstanceId,
    revision: symbiote_kernel::RevisionId,
    job: symbiote_kernel::JobId,
    transition: symbiote_petri::TransitionId,
) -> Value {
    let binding = compiled_binding_for_job(compiled, scope, transition, None);
    let mut obj = serde_json::Map::from_iter([
        ("format_version".to_owned(), Value::from(CliOutputFormatVersion::CURRENT.as_u8())),
        ("event".to_owned(), Value::from("job_created")),
        ("event_id".to_owned(), Value::from(event_id)),
        ("depth".to_owned(), Value::from(depth)),
        ("scope_id".to_owned(), Value::from(scope.as_u64())),
        ("revision".to_owned(), Value::from(revision.as_u64())),
        ("job_id".to_owned(), Value::from(job.as_u64())),
        ("transition_id".to_owned(), Value::from(transition.as_u16())),
        ("step_kind".to_owned(), json!(binding.map(|b| b.kind().as_str()))),
        ("task_id".to_owned(), json!(binding.and_then(TaskBinding::task_id).map(TaskId::as_str))),
    ]);
    if let Some(attempt) = binding.and_then(TaskBinding::attempt) {
        drop(obj.insert("try_number".to_owned(), Value::from(attempt.try_number().as_u8())));
        drop(obj.insert("max_tries".to_owned(), Value::from(attempt.max_tries().as_u8())));
    }
    Value::Object(obj)
}

fn format_job_failed_json(
    event_id: &str,
    depth: u32,
    job: symbiote_kernel::JobId,
    reason: FailureKind,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
    timeout: Option<TaskTimeout>,
) -> Value {
    let failure_class = failure_diagnostic.map_or(reason.as_str(), |d| d.class().as_str());
    let limit_message;
    let diagnostic = if let Some(limit) = timeout
        && reason == FailureKind::TimedOut
        && failure_diagnostic
            .is_none_or(|d| d.class() == symbiote_adapter_cli::CliFailureClass::TimedOut)
    {
        limit_message = format!("worker stopped at the hard limit (--task-timeout {limit})");
        limit_message.as_str()
    } else {
        failure_diagnostic.map_or(default_failure_summary(reason), CliFailureDiagnostic::summary)
    };
    let exit_code = failure_diagnostic
        .and_then(CliFailureDiagnostic::exit)
        .and_then(ProcessExit::exit_code)
        .map(ExitCode::as_u8);
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "job_failed", "event_id": event_id, "depth": depth,
        "job_id": job.as_u64(), "reason": reason.as_str(),
        "failure_class": failure_class, "diagnostic": diagnostic,
        "exit_code": exit_code,
    })
}

fn job_fact_progress_json(
    event: &'static str,
    event_id: &str,
    depth: u32,
    job: symbiote_kernel::JobId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": event,
        "event_id": event_id,
        "depth": depth,
        "job_id": job.as_u64(),
    })
}

fn steering_fact_progress_json(
    event: &'static str,
    event_id: &str,
    depth: u32,
    guidance: Option<&str>,
) -> Value {
    let format_version = CliOutputFormatVersion::CURRENT.as_u8();
    match guidance {
        Some(g) => json!({
            "format_version": format_version,
            "event": event,
            "event_id": event_id,
            "depth": depth,
            "guidance": g,
        }),
        None => json!({
            "format_version": format_version,
            "event": event,
            "event_id": event_id,
            "depth": depth,
        }),
    }
}

/// Format one `Accepted` [`Fact`] as a single-line NDJSON progress notification,
/// attaching optional [`CliFailureDiagnostic`] detail for `Fact::JobFailed`.
#[must_use]
pub fn format_fact_progress_ndjson_with_diagnostic(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
) -> String {
    format_plan_fact_progress_ndjson(accepted, compiled, failure_diagnostic, None, None)
}

pub(super) fn format_plan_fact_progress_ndjson(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
    timeout: Option<TaskTimeout>,
    stop_wait: Option<(&str, u64)>,
) -> String {
    let mut payload = plan_fact_progress_json(accepted, compiled, failure_diagnostic, timeout);
    if let (Fact::JobSucceeded { job, .. }, Some(diagnostic), Some(limit)) =
        (accepted.payload(), failure_diagnostic, timeout)
    {
        payload["failure_class"] = diagnostic.class().as_str().into();
        payload["diagnostic"] = super::gate_worker::timeout_notice(*job, limit).into();
    }
    if let Some((name, ms)) = stop_wait {
        payload["stop_unconfirmed_ms"] = ms.into();
        payload["stop_note"] = format!("{name} stop was unconfirmed for {ms} ms.").into();
    }
    payload.to_string()
}

pub(super) fn plan_fact_progress_json(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
    timeout: Option<TaskTimeout>,
) -> Value {
    let event_id = accepted.id().to_string();
    let depth = accepted.depth().as_u32();
    let format_version = CliOutputFormatVersion::CURRENT.as_u8();
    match accepted.payload() {
        Fact::SessionStarted { session, .. } => json!({
            "format_version": format_version, "event": "session_started",
            "event_id": event_id, "depth": depth, "session_id": session.as_u64(),
        }),
        Fact::JobCreated { scope, revision, job, transition, .. } => format_job_created_json(
            &event_id,
            depth,
            compiled,
            *scope,
            *revision,
            *job,
            *transition,
        ),
        Fact::JobSubmitted { job, producer_descriptor_id, .. } => {
            job_submitted_progress_json(&event_id, depth, *job, producer_descriptor_id.as_ref())
        }
        Fact::JobRunning { job, .. } => {
            job_fact_progress_json("job_running", &event_id, depth, *job)
        }
        Fact::JobInDoubt { job, .. } => {
            job_fact_progress_json("job_in_doubt", &event_id, depth, *job)
        }
        Fact::JobSucceeded {
            job,
            outcome,
            output_context_id: ctx,
            proposed_expansion: exp,
            ..
        } => job_succeeded_progress_json(&event_id, depth, *job, *outcome, *ctx, exp.is_some()),
        Fact::JobFailed { job, reason, .. } => {
            format_job_failed_json(&event_id, depth, *job, *reason, failure_diagnostic, timeout)
        }
        Fact::JobCancelled { job, .. } => {
            job_fact_progress_json("job_cancelled", &event_id, depth, *job)
        }
        Fact::JobRetried { superseded, replacement, .. } => {
            job_retried_progress_json(&event_id, depth, *superseded, *replacement)
        }
        Fact::CancelRequested { job, .. } => {
            job_fact_progress_json("cancel_requested", &event_id, depth, *job)
        }
        Fact::CancelAcknowledged { job, .. } => {
            job_fact_progress_json("cancel_acknowledged", &event_id, depth, *job)
        }
        Fact::RetryEvidenceRecorded { job, .. } => {
            job_fact_progress_json("retry_evidence_recorded", &event_id, depth, *job)
        }
        Fact::LateNotificationRecorded { job, .. } => {
            job_fact_progress_json("late_notification_recorded", &event_id, depth, *job)
        }
        Fact::SpliceAdmitted { scope, new_revision, .. } => {
            splice_admitted_progress_json(&event_id, depth, *scope, *new_revision)
        }
        Fact::SpliceRejected { scope, reason, .. } => {
            splice_rejected_progress_json(&event_id, depth, *scope, *reason)
        }
        Fact::CompositeEntered { parent_scope, child_scope, transition, .. } => {
            composite_entered_progress_json(
                &event_id,
                depth,
                *parent_scope,
                *child_scope,
                *transition,
            )
        }
        Fact::CompositeEntryRejected { parent_scope, transition, reason, .. } => {
            composite_rejected_progress_json(&event_id, depth, *parent_scope, *transition, *reason)
        }
        Fact::CompositeExited { parent_scope, child_scope, .. } => {
            composite_exited_progress_json(&event_id, depth, *parent_scope, *child_scope)
        }
        Fact::AdmissionsPaused { .. } => {
            steering_fact_progress_json("admissions_paused", &event_id, depth, None)
        }
        Fact::AdmissionsResumed { .. } => {
            steering_fact_progress_json("admissions_resumed", &event_id, depth, None)
        }
        Fact::SteeringGuidanceQueued { guidance, .. } => steering_fact_progress_json(
            "steering_guidance_queued",
            &event_id,
            depth,
            Some(guidance.as_str()),
        ),
        Fact::SessionCompleted { session, head_context_id, .. } => {
            session_completed_progress_json(&event_id, depth, *session, *head_context_id)
        }
        Fact::SessionCancelled { session, .. } => {
            session_cancelled_progress_json(&event_id, depth, *session)
        }
        Fact::ContextUpdated { session, previous_head, context_id, .. } => {
            context_updated_progress_json(&event_id, depth, *session, *previous_head, *context_id)
        }
    }
}

fn job_submitted_progress_json(
    event_id: &str,
    depth: u32,
    job: JobId,
    producer_descriptor_id: Option<&symbiote_kernel::ArtifactDigest>,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "job_submitted",
        "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
        "producer_descriptor_id": producer_descriptor_id.map(symbiote_kernel::ArtifactDigest::as_str),
    })
}

fn job_retried_progress_json(
    event_id: &str,
    depth: u32,
    superseded: JobId,
    replacement: JobId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "job_retried",
        "event_id": event_id, "depth": depth,
        "superseded_job_id": superseded.as_u64(), "replacement_job_id": replacement.as_u64(),
    })
}

fn job_succeeded_progress_json(
    event_id: &str,
    depth: u32,
    job: JobId,
    outcome: symbiote_petri::GuardTag,
    output_context_id: symbiote_context::ContextId,
    has_expansion: bool,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "job_succeeded",
        "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
        "outcome": outcome.as_inner(), "output_context_id": output_context_id.into_inner(),
        "has_expansion": has_expansion,
    })
}

fn splice_admitted_progress_json(
    event_id: &str,
    depth: u32,
    scope: ScopeInstanceId,
    new_revision: RevisionId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "splice_admitted",
        "event_id": event_id, "depth": depth,
        "scope_id": scope.as_u64(), "new_revision": new_revision.as_u64(),
    })
}

fn splice_rejected_progress_json(
    event_id: &str,
    depth: u32,
    scope: ScopeInstanceId,
    reason: symbiote_kernel::SpliceRejectionReason,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "splice_rejected",
        "event_id": event_id, "depth": depth,
        "scope_id": scope.as_u64(), "reason": reason.as_str(),
    })
}

fn composite_entered_progress_json(
    event_id: &str,
    depth: u32,
    parent_scope: ScopeInstanceId,
    child_scope: ScopeInstanceId,
    transition: TransitionId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "composite_entered",
        "event_id": event_id, "depth": depth,
        "parent_scope_id": parent_scope.as_u64(), "child_scope_id": child_scope.as_u64(),
        "transition_id": transition.as_inner(),
    })
}

fn composite_rejected_progress_json(
    event_id: &str,
    depth: u32,
    parent_scope: ScopeInstanceId,
    transition: TransitionId,
    reason: symbiote_kernel::CompositeEntryRejectionReason,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "composite_entry_rejected",
        "event_id": event_id, "depth": depth,
        "parent_scope_id": parent_scope.as_u64(), "transition_id": transition.as_inner(),
        "reason": reason.as_str(),
    })
}

fn composite_exited_progress_json(
    event_id: &str,
    depth: u32,
    parent_scope: ScopeInstanceId,
    child_scope: ScopeInstanceId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "composite_exited",
        "event_id": event_id, "depth": depth,
        "parent_scope_id": parent_scope.as_u64(), "child_scope_id": child_scope.as_u64(),
    })
}

fn session_completed_progress_json(
    event_id: &str,
    depth: u32,
    session: symbiote_kernel::SessionId,
    head_context_id: symbiote_context::ContextId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "session_completed",
        "event_id": event_id, "depth": depth,
        "session_id": session.as_u64(), "head_context_id": head_context_id.as_u64(),
    })
}

fn session_cancelled_progress_json(
    event_id: &str,
    depth: u32,
    session: symbiote_kernel::SessionId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "session_cancelled",
        "event_id": event_id, "depth": depth, "session_id": session.as_u64(),
    })
}

fn context_updated_progress_json(
    event_id: &str,
    depth: u32,
    session: symbiote_kernel::SessionId,
    previous_head: symbiote_context::ContextId,
    context_id: symbiote_context::ContextId,
) -> Value {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(), "event": "context_updated",
        "event_id": event_id, "depth": depth,
        "session_id": session.as_u64(),
        "previous_head": previous_head.as_u64(),
        "context_id": context_id.as_u64(),
    })
}

/// Format one `Accepted` [`Fact`] as a single-line NDJSON progress notification.
#[must_use]
pub fn format_fact_progress_ndjson(accepted: &Accepted<Fact>, compiled: &CompiledPlan) -> String {
    format_fact_progress_ndjson_with_diagnostic(accepted, compiled, None)
}

pub(super) fn format_report_refused_ndjson(id: EventId, reason: &str) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "report_refused",
        "event_id": id.to_string(),
        "reason": reason,
    })
    .to_string()
}

pub(super) fn format_report_dropped_ndjson(job: JobId, cause: &ReportDropCause) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "report_dropped",
        "job_id": job.as_u64(),
        "reason": cause.to_string(),
    })
    .to_string()
}

pub(super) fn format_session_recovered_ndjson(
    session_id: SessionId,
    accepted_events: usize,
) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "session_recovered",
        "session_id": session_id.as_u64(),
        "accepted_events": accepted_events,
    })
    .to_string()
}

pub(super) fn format_completed_ndjson(
    session_id: SessionId,
    ticks: usize,
    blocked_polls: u64,
    accepted_events: usize,
) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "completed",
        "session_id": session_id.as_u64(),
        "ticks": ticks,
        "blocked_polls": blocked_polls,
        "accepted_events": accepted_events,
    })
    .to_string()
}

pub(super) fn format_halted_ndjson(kind: HaltKind) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "halted",
        "halt_kind": kind.as_str(),
    })
    .to_string()
}

pub(super) fn format_in_doubt_halted_ndjson(jobs: &InDoubtJobList) -> String {
    let entries: Vec<Value> = jobs
        .iter()
        .map(|j| {
            json!({
                "job_id": j.job_id.as_u64(),
                "scope_id": j.scope_id.as_u64(),
                "transition_id": *j.transition_id.as_inner(),
                "task_id": j.task_id.as_ref().map(TaskId::as_str),
            })
        })
        .collect();
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "halted",
        "halt_kind": "in_doubt",
        "in_doubt_jobs": entries,
    })
    .to_string()
}

fn try_number(attempt: Option<TaskAttempt>) -> u8 {
    attempt.map_or(1, |attempt| attempt.try_number().as_u8())
}

pub(super) fn format_task_soft_limit_ndjson(
    job: JobId,
    task: &BoundTask,
    timeout: TaskTimeout,
) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "task_soft_limit",
        "job_id": job.as_u64(),
        "task_id": task.task_id().as_str(),
        "try_number": try_number(task.attempt()),
        "soft_limit": timeout.soft_limit().to_string(),
        "hard_limit": timeout.to_string(),
    })
    .to_string()
}

pub(super) fn format_worker_stop_unconfirmed(
    notice: &StopNotice<'_>,
    binding: Option<&TaskBinding>,
    deadline: Option<symbiote_runtime::EpochMillis>,
    waited_ms: u64,
    polls_left: usize,
) -> (String, String) {
    let task_id = binding.and_then(TaskBinding::task_id).map(TaskId::as_str);
    let attempt = try_number(binding.and_then(TaskBinding::attempt));
    let job = notice.job.as_u64();
    let timeout = notice.timeout;
    let mut event = json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "worker_stop_unconfirmed",
        "job_id": job, "task_id": task_id, "try_number": attempt,
        "reason": notice.reason.as_str(), "diagnostic": notice.diagnostic,
        "last_error": notice.last_error,
        "exited_on_own": notice.answer_held, "answer_held": notice.answer_held,
        "elapsed_ms": notice.elapsed_ms, "stop_unconfirmed_ms": waited_ms,
        "deadline_epoch_ms": deadline.map(symbiote_runtime::EpochMillis::as_millis),
        "hard_limit": timeout.to_string(), "remaining_blocked_polls": polls_left,
    });
    let (subject, limit) = match binding.map(TaskBinding::kind) {
        Some(kind @ (PlanStepKind::Gate | PlanStepKind::GateTrial)) => {
            event["step_kind"] = kind.as_str().into();
            ("gate", "gate")
        }
        _ => ("worker", "task"),
    };
    let held = if notice.answer_held {
        "The worker exited on its own. Its answer is held back. "
    } else {
        ""
    };
    let advice = if notice.can_confirm {
        format!(
            "Waiting for confirmation with {polls_left} polls left ({limit} limit {timeout}). \
             Check the process group and signal permissions."
        )
    } else {
        format!(
            "Waiting cannot confirm it, and the run goes on for up to {polls_left} polls. \
             Interrupt the run, check for processes that still run, and settle the job with \
             sym reconcile if the run has a state directory."
        )
    };
    let line = format!(
        "Task {}, job {job}, try {attempt}. {}. {held}sym cannot confirm that all {subject} \
         processes stopped ({}). {advice}",
        task_id.unwrap_or("unknown"),
        notice.diagnostic,
        notice.last_error,
    );
    (event.to_string(), line)
}

/// Structured per-worker streaming progress, token, and cost telemetry payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerTelemetryEvent {
    /// Identifier of the active or completed `Job`.
    pub job_id: JobId,
    /// Monotonic elapsed execution time in milliseconds.
    pub elapsed_ms: u64,
    /// Total stdout and stderr bytes observed from the worker.
    pub bytes_observed: u64,
    /// Optional validated provider token accounting telemetry.
    pub token_usage: Option<TokenUsage>,
    /// Optional estimated integer micro-USD cost telemetry.
    pub cost_micros: Option<CostMicros>,
}

impl WorkerTelemetryEvent {
    /// Build a [`WorkerTelemetryEvent`] from a CLI worker progress snapshot
    /// without token or cost accounting fields.
    #[inline]
    #[must_use]
    pub const fn from_worker_progress(progress: WorkerProgressTelemetry) -> Self {
        Self {
            job_id: progress.job_id,
            elapsed_ms: progress.elapsed_ms,
            bytes_observed: progress.bytes_observed,
            token_usage: None,
            cost_micros: None,
        }
    }

    /// Attach optional [`TokenUsage`] and [`CostMicros`] accounting telemetry.
    #[inline]
    #[must_use]
    pub const fn with_accounting(
        mut self,
        token_usage: Option<TokenUsage>,
        cost_micros: Option<CostMicros>,
    ) -> Self {
        self.token_usage = token_usage;
        self.cost_micros = cost_micros;
        self
    }
}

/// Format one [`WorkerTelemetryEvent`] as a single-line NDJSON telemetry notification.
#[must_use]
pub fn format_worker_telemetry_ndjson(telemetry: &WorkerTelemetryEvent) -> String {
    let token_usage = telemetry.token_usage.map(|usage| {
        json!({
            "input_tokens": usage.input_tokens().as_u64(),
            "cached_input_tokens": usage.cached_input_tokens().as_u64(),
            "output_tokens": usage.output_tokens().as_u64(),
            "reasoning_tokens": usage.reasoning_tokens().as_u64(),
            "total_tokens": usage.total_tokens().as_u64(),
        })
    });
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "worker_telemetry",
        "job_id": telemetry.job_id.as_u64(),
        "elapsed_ms": telemetry.elapsed_ms,
        "bytes_observed": telemetry.bytes_observed,
        "token_usage": token_usage,
        "cost_micros": telemetry.cost_micros.map(CostMicros::as_u64),
    })
    .to_string()
}

/// Format one coordinator steering transition or guidance injection as a
/// single-line NDJSON notification.
#[must_use]
pub fn format_steering_applied_ndjson(
    steering_state: CoordinatorSteeringState,
    pending_guidance_count: usize,
    guidance: Option<&SteeringGuidance>,
) -> String {
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "steering_applied",
        "steering_state": steering_state.as_str(),
        "pending_guidance_count": pending_guidance_count,
        "guidance": guidance.map(SteeringGuidance::as_str),
    })
    .to_string()
}

/// Format the process containment enforced for every worker of this run as a
/// single-line NDJSON notification.
///
/// Under [`ContainmentTier::ProcessGroupOnly`] a confirmed stop or an
/// acknowledged cancel does not prove that every descendant is dead, so the
/// diagnostic says what can survive.
#[must_use]
pub fn format_process_containment_ndjson(tier: ContainmentTier) -> String {
    let diagnostic = match tier {
        ContainmentTier::FullContainment => {
            "cancel kills every process in the cgroup of a worker, including descendants that start a new session"
        }
        ContainmentTier::ProcessGroupOnly => {
            "cancel stops only the process group of a worker; a descendant that starts a new session can keep running"
        }
    };
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "process_containment",
        "containment_tier": tier.as_str(),
        "diagnostic": diagnostic,
    })
    .to_string()
}

/// Format a signal notification. The wire field `cancelled_job_ids` lists the
/// Jobs signalled to stop, including those without a cancellation request.
#[must_use]
pub fn format_interrupted_ndjson(
    resumability: &InterruptResumability,
    cancelled_job_ids: &[JobId],
) -> String {
    let resumability = match resumability {
        InterruptResumability::Clean(mode) => mode.as_str(),
        InterruptResumability::TransientInDoubt
        | InterruptResumability::TransientStopUnconfirmed(_) => "transient",
        InterruptResumability::ReconcileRequired | InterruptResumability::StopUnconfirmed(_) => {
            "reconcile_required"
        }
    };
    let cancelled: Vec<u64> = cancelled_job_ids.iter().map(|job| job.as_u64()).collect();
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "interrupted",
        "resumability": resumability,
        "cancelled_job_ids": cancelled,
    })
    .to_string()
}
