//! NDJSON progress event formatting for `symbiote run-plan`.

use serde_json::{Value, json};
use symbiote_adapter_cli::{CliFailureDiagnostic, ExitCode, ProcessExit};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{Fact, FailureKind, SessionId};
use symbiote_plan::{CompiledPlan, TaskBinding, TaskId};

use crate::format::CliOutputFormatVersion;
use crate::session::HaltKind;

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
    json!({
        "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
        "event": "job_created", "event_id": event_id, "depth": depth,
        "scope_id": scope.as_u64(), "revision": revision.as_u64(),
        "job_id": job.as_u64(), "transition_id": transition.as_inner(),
        "step_kind": binding.map(|b| b.kind().as_str()),
        "task_id": binding.and_then(TaskBinding::task_id).map(TaskId::as_str),
    })
}

fn format_job_failed_json(
    event_id: &str,
    depth: u32,
    job: symbiote_kernel::JobId,
    reason: FailureKind,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
) -> Value {
    let failure_class = failure_diagnostic.map_or(reason.as_str(), |d| d.class().as_str());
    let diagnostic =
        failure_diagnostic.map_or(default_failure_summary(reason), CliFailureDiagnostic::summary);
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

/// Format one `Accepted` [`Fact`] as a single-line NDJSON progress notification,
/// attaching optional [`CliFailureDiagnostic`] detail for `Fact::JobFailed`.
#[must_use]
pub fn format_fact_progress_ndjson_with_diagnostic(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
) -> String {
    let event_id = accepted.id().to_string();
    let depth = accepted.depth().as_u32();
    let format_version = CliOutputFormatVersion::CURRENT.as_u8();
    let payload: Value = match accepted.payload() {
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
        Fact::JobSubmitted { job, producer_descriptor_id, .. } => json!({
            "format_version": format_version, "event": "job_submitted",
            "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
            "producer_descriptor_id": producer_descriptor_id
                .as_ref()
                .map(symbiote_kernel::ArtifactDigest::as_str),
        }),
        Fact::JobRunning { job, .. } => {
            job_fact_progress_json("job_running", &event_id, depth, *job)
        }
        Fact::JobInDoubt { job, .. } => {
            job_fact_progress_json("job_in_doubt", &event_id, depth, *job)
        }
        Fact::JobSucceeded { job, outcome, output_context_id, proposed_expansion, .. } => json!({
            "format_version": format_version, "event": "job_succeeded",
            "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
            "outcome": outcome.as_inner(), "output_context_id": output_context_id.into_inner(),
            "has_expansion": proposed_expansion.is_some(),
        }),
        Fact::JobFailed { job, reason, .. } => {
            format_job_failed_json(&event_id, depth, *job, *reason, failure_diagnostic)
        }
        Fact::JobCancelled { job, .. } => {
            job_fact_progress_json("job_cancelled", &event_id, depth, *job)
        }
        Fact::JobRetried { superseded, replacement, .. } => json!({
            "format_version": format_version, "event": "job_retried",
            "event_id": event_id, "depth": depth,
            "superseded_job_id": superseded.as_u64(), "replacement_job_id": replacement.as_u64(),
        }),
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
        Fact::SpliceAdmitted { scope, new_revision, .. } => json!({
            "format_version": format_version, "event": "splice_admitted",
            "event_id": event_id, "depth": depth,
            "scope_id": scope.as_u64(), "new_revision": new_revision.as_u64(),
        }),
        Fact::SpliceRejected { scope, reason, .. } => json!({
            "format_version": format_version, "event": "splice_rejected",
            "event_id": event_id, "depth": depth,
            "scope_id": scope.as_u64(), "reason": reason.as_str(),
        }),
        Fact::CompositeEntered { parent_scope, child_scope, transition, .. } => json!({
            "format_version": format_version, "event": "composite_entered",
            "event_id": event_id, "depth": depth,
            "parent_scope_id": parent_scope.as_u64(), "child_scope_id": child_scope.as_u64(),
            "transition_id": transition.as_inner(),
        }),
        Fact::CompositeEntryRejected { parent_scope, transition, reason, .. } => json!({
            "format_version": format_version, "event": "composite_entry_rejected",
            "event_id": event_id, "depth": depth,
            "parent_scope_id": parent_scope.as_u64(), "transition_id": transition.as_inner(),
            "reason": reason.as_str(),
        }),
        Fact::CompositeExited { parent_scope, child_scope, .. } => json!({
            "format_version": format_version, "event": "composite_exited",
            "event_id": event_id, "depth": depth,
            "parent_scope_id": parent_scope.as_u64(), "child_scope_id": child_scope.as_u64(),
        }),
    };
    payload.to_string()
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
