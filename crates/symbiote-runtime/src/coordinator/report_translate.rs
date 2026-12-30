//! Normalization and translation of `WorkerReport` values into kernel `Command`s.

use core::hash::Hash;

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::{ContextError, ContextId, ContextItemBytes, ContextStore};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionView, FailureKind, JobId, JobPhase, KernelError,
};
use symbiote_petri::GuardTag;

use super::persisted::PersistedState;
use super::{MAX_LATE_NOTIFICATION_DETAIL_BYTES, RuntimeError};
use crate::event_store::ContextStoreSink;
use crate::worker::{ExpansionProposal, WorkerReport};

pub(super) fn normalize_worker_report<Item>(mut report: WorkerReport<Item>) -> WorkerReport<Item> {
    if let WorkerReport::LateNotification { detail, .. } = &mut report
        && detail.len() > MAX_LATE_NOTIFICATION_DETAIL_BYTES
    {
        let cut = detail.floor_char_boundary(MAX_LATE_NOTIFICATION_DETAIL_BYTES);
        detail.truncate(cut);
    }
    report
}

pub(super) fn translate_worker_report<Item, S, P, C>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &mut ContextStore<Item>,
    context_sink: &mut C,
    report: &WorkerReport<Item>,
) -> Result<(Command, Option<(PatternId, PatternVersion)>), RuntimeError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    P: PatternCatalog<CapabilityId, GuardTag>,
    C: ContextStoreSink<Item>,
{
    match report {
        WorkerReport::Started { job } => Ok((Command::MarkRunning { job: *job }, None)),
        WorkerReport::InDoubt { job } => Ok((Command::MarkInDoubt { job: *job }, None)),
        WorkerReport::Reconciled { job } => Ok((Command::ReconcileRunning { job: *job }, None)),
        WorkerReport::RetryEvidence { job, evidence } => {
            Ok((Command::RecordRetryEvidence { job: *job, evidence: *evidence }, None))
        }
        WorkerReport::CancelAcknowledged { job, cancel_event } => {
            Ok((Command::AcknowledgeCancel { job: *job, cancel_event: *cancel_event }, None))
        }
        WorkerReport::Failed { job, reason } => {
            Ok((failure_command(persisted.view(), *job, *reason), None))
        }
        WorkerReport::NotDone { job } => {
            Ok((failure_command(persisted.view(), *job, FailureKind::CapabilityError), None))
        }
        WorkerReport::LateNotification { job, detail } => {
            Ok((Command::RecordLateNotification { job: *job, detail: detail.clone() }, None))
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            translate_succeeded_worker_report(
                persisted,
                catalog,
                contexts,
                context_sink,
                *job,
                *outcome,
                context_delta,
                expansion.as_ref(),
            )
        }
    }
}

fn failure_command(view: ExecutionView<'_>, job: JobId, reason: FailureKind) -> Command {
    if view.job(job).is_some_and(|rec| rec.phase() == JobPhase::Created) {
        // Route premature reports to a refused transition so the event ID is
        // consumed without terminating work the worker has never received.
        Command::MarkRunning { job }
    } else {
        Command::ReportFailure { job, reason }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separating Succeeded translation from general worker report dispatch"
)]
fn translate_succeeded_worker_report<Item, S, P, C>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &mut ContextStore<Item>,
    context_sink: &mut C,
    job: JobId,
    outcome: GuardTag,
    context_delta: &[Item],
    expansion: Option<&ExpansionProposal>,
) -> Result<(Command, Option<(PatternId, PatternVersion)>), RuntimeError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    P: PatternCatalog<CapabilityId, GuardTag>,
    C: ContextStoreSink<Item>,
{
    if persisted.view().job(job).is_none_or(|rec| rec.phase() != JobPhase::Running) {
        return Ok((
            Command::ReportSuccess {
                job,
                outcome,
                output_context_id: ContextId::const_new::<1>(),
                proposed_expansion: None,
            },
            None,
        ));
    }

    let (proposed_expansion, resolved_pattern) = match expansion {
        None => (None, None),
        Some(proposal) => {
            let Some((wf, resolved_pat)) = proposal.resolve_with_pattern(catalog) else {
                return Ok((
                    Command::ReportFailure { job, reason: FailureKind::ValidationRejected },
                    None,
                ));
            };
            (Some(wf), resolved_pat)
        }
    };

    let input = match persisted.derive_effective_input(job, contexts) {
        Ok(input) => input,
        Err(KernelError::Context(
            ContextError::LimitExceeded | ContextError::ByteLimitExceeded,
        )) => {
            return Ok((
                Command::ReportFailure { job, reason: FailureKind::ValidationRejected },
                None,
            ));
        }
        Err(err) => return Err(RuntimeError::Kernel(err)),
    };
    let Ok(extended) = input.context().extend(context_delta) else {
        return Ok((Command::ReportFailure { job, reason: FailureKind::ValidationRejected }, None));
    };
    let output_context_id = match contexts
        .intern_with_persist(extended, |id, ctx| context_sink.persist_context(id, ctx))
    {
        Ok(inner) => inner.map_err(RuntimeError::Context)?,
        Err(err) if err.is_permanent_record_error() => {
            return Ok((
                Command::ReportFailure { job, reason: FailureKind::ValidationRejected },
                None,
            ));
        }
        Err(err) => return Err(RuntimeError::Store(err)),
    };
    contexts.get(output_context_id).map_or(Ok(()), |stored| {
        context_sink.ensure_persisted(output_context_id, stored).map_err(RuntimeError::Store)
    })?;

    Ok((
        Command::ReportSuccess { job, outcome, output_context_id, proposed_expansion },
        resolved_pattern,
    ))
}
