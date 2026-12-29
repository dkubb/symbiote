//! Recovery reconciliation, cancel deadlines, worker fencing, report cursors, and unacked report replay.

use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::{ContextItemBytes, ContextStore};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{
    CapabilityId, EpochMillis, ExecutionView, Fact, FailureKind, JobId, JobPhase, KernelError,
    check_cancel_observed_deadline_expired,
};
use symbiote_petri::{GuardTag, WorkflowNet};

use super::digest::compute_worker_report_digest;
use super::persisted::{PersistedState, Settled};
use super::report_translate::normalize_worker_report;
use super::{
    MAX_CANCEL_TERMINAL_WAIT_MILLIS, PendingWorkerReport, ReportDropCause, ReportRefusalReason,
    RuntimeError, SettledReport, TickOutcome, WORKER_PRODUCER,
};
use crate::domain::{JobReportCursor, JobReportSeq, WorkerReportDigest};
use crate::event_store::{AcceptedReportMetadata, EventLogStore, ExpansionProposalIdentity};
use crate::held_report::{HeldReport, HeldReportFate, NumberRecord};
use crate::job_watch::{JobWatches, ReportOrigin};
use crate::refusal_limit::{RefusalRoom, refusal_room};
use crate::report_cursors::{ReportCursors, may_have_number};
use crate::worker::{CancelSignal, ExpansionProposal, WorkerPort, WorkerReport};

/// Decide anew for every submitted `Job` whether it must be checked for a worker.
pub(super) fn watch_jobs_after_worker_change(
    watches: &mut JobWatches,
    view: ExecutionView<'_>,
    new_worker: bool,
    owned: &dyn Fn(JobId) -> bool,
) {
    // The present worker can only lose a job that it claimed, and those are known in `watches`.
    let jobs = if new_worker {
        view.event_log()
            .accepted()
            .iter()
            .filter_map(|accepted| {
                if let Fact::JobSubmitted { job, .. } = accepted.payload() {
                    Some(*job)
                } else {
                    None
                }
            })
            .collect()
    } else {
        collect_cancel_observed_jobs(view)
    };
    watches.worker_changed(
        jobs,
        new_worker,
        &|job| view.job(job).map(symbiote_kernel::JobRecord::phase),
        owned,
    );
}

pub(super) fn collect_cancel_observed_jobs(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut observed = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        if let Fact::CancelAcknowledged { job, .. } = accepted.payload()
            && view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::CancelObserved)
        {
            let _ = observed.insert(*job);
        }
    }
    observed
}

pub(super) fn find_expired_cancel_observed_job(
    view: ExecutionView<'_>,
    now: EpochMillis,
) -> Option<JobId> {
    view.event_log()
        .accepted()
        .iter()
        .filter_map(|accepted| match accepted.payload() {
            Fact::CancelAcknowledged { job, .. }
                if view.job(*job).is_some_and(|rec| {
                    check_cancel_observed_deadline_expired(rec.lifecycle, now)
                }) =>
            {
                Some(*job)
            }
            _ => None,
        })
        .min()
}

pub(super) fn record_cancel_terminal_deadline(
    deadlines: &mut BTreeMap<JobId, EpochMillis>,
    job: JobId,
    now: Option<EpochMillis>,
) {
    if let Some(now) = now {
        let _ = deadlines
            .entry(job)
            .or_insert_with(|| now.saturating_add_millis(MAX_CANCEL_TERMINAL_WAIT_MILLIS));
    }
}

pub(super) fn init_cancel_terminal_deadlines(
    view: ExecutionView<'_>,
    now: Option<EpochMillis>,
) -> BTreeMap<JobId, EpochMillis> {
    let mut deadlines = BTreeMap::new();
    for job in collect_cancel_observed_jobs(view) {
        record_cancel_terminal_deadline(&mut deadlines, job, now);
    }
    deadlines
}

pub(super) fn check_cancel_terminal_overdue(
    view: ExecutionView<'_>,
    deadlines: &mut BTreeMap<JobId, EpochMillis>,
    now: Option<EpochMillis>,
    outcome: TickOutcome,
) -> Result<TickOutcome, RuntimeError> {
    if outcome.kind().made_progress() {
        return Ok(outcome);
    }
    deadlines
        .retain(|job, _| view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::CancelObserved));
    let Some(now) = now else {
        return Ok(outcome);
    };
    deadlines
        .iter()
        .find(|(_, deadline)| now.has_reached(**deadline))
        .map_or(Ok(outcome), |(&job, _)| Err(RuntimeError::CancelTerminalOverdue(job)))
}

pub(super) fn collect_outstanding_cancel_jobs(view: ExecutionView<'_>) -> BTreeMap<JobId, EventId> {
    let mut pending_cancels = BTreeMap::new();
    for accepted in view.event_log().accepted() {
        if let Fact::CancelRequested { job, .. } = accepted.payload() {
            let _ = pending_cancels.insert(*job, accepted.id());
        }
    }
    pending_cancels
}

pub(super) fn collect_retired_jobs(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut retired = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        let maybe_job = match accepted.payload() {
            Fact::JobSucceeded { job, .. }
            | Fact::JobFailed { job, .. }
            | Fact::JobCancelled { job, .. } => Some(*job),
            Fact::JobRetried { superseded, .. } => Some(*superseded),
            _ => None,
        };
        if let Some(job) = maybe_job {
            let _ = retired.insert(job);
        }
    }
    retired
}

pub(super) fn fence_worker_job<Item, W: WorkerPort<Item>>(
    view: ExecutionView<'_>,
    worker: &mut W,
    job: JobId,
) {
    let signal = view
        .cancel_requested_event(job)
        .map_or(CancelSignal::FenceRetired, CancelSignal::Requested);
    worker.send_cancel(job, signal);
}

pub(super) fn redeliver_outstanding_cancels<Item, W: WorkerPort<Item>>(
    view: ExecutionView<'_>,
    worker: &mut W,
) {
    let cancel_jobs = collect_outstanding_cancel_jobs(view);
    for (&job, &cancel_event) in &cancel_jobs {
        worker.send_cancel(job, CancelSignal::Requested(cancel_event));
    }
    for job in collect_retired_jobs(view) {
        if !cancel_jobs.contains_key(&job) {
            worker.send_cancel(job, CancelSignal::FenceRetired);
        }
    }
}

pub(crate) const fn fact_worker_report_job(fact: &Fact) -> Option<JobId> {
    match fact {
        Fact::JobRunning { job, .. }
        | Fact::JobInDoubt { job, .. }
        | Fact::RetryEvidenceRecorded { job, .. }
        | Fact::CancelAcknowledged { job, .. }
        | Fact::JobSucceeded { job, .. }
        | Fact::JobFailed { job, .. }
        | Fact::JobCancelled { job, .. }
        | Fact::LateNotificationRecorded { job, .. } => Some(*job),
        Fact::SessionStarted { .. }
        | Fact::SessionCompleted { .. }
        | Fact::SessionCancelled { .. }
        | Fact::ContextUpdated { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. } => None,
    }
}

pub(super) fn classify_sequenced_number_record(
    view: ExecutionView<'_>,
    stored: Option<JobReportCursor>,
    lookup_metadata: &dyn Fn(EventId) -> Option<AcceptedReportMetadata>,
    job: JobId,
    seq: JobReportSeq,
    report_digest: WorkerReportDigest,
) -> HeldReport {
    if !stored.is_some_and(|cursor| cursor.is_consumed(seq)) {
        return HeldReport::Sequenced { seq, stored, record: NumberRecord::Unknown };
    }
    let place = Some((job, JobReportCursor::after_consumed(seq)));
    let digest = view
        .event_log()
        .accepted()
        .iter()
        .rev()
        .filter(|event| *event.id().producer() == WORKER_PRODUCER.as_u16())
        .filter_map(|event| lookup_metadata(event.id()))
        .find(|metadata| metadata.job_report_cursor == place)
        .and_then(|metadata| metadata.report_digest);
    let record = digest.map_or(NumberRecord::Unknown, |digest| {
        if digest == report_digest { NumberRecord::Same } else { NumberRecord::Different }
    });
    HeldReport::Sequenced { seq, stored, record }
}

pub(super) fn lookup_report_metadata(
    store: &dyn EventLogStore,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    id: EventId,
) -> Option<AcceptedReportMetadata> {
    in_memory_metadata.get(&id).cloned().or_else(|| store.accepted_report_metadata(id))
}

pub(super) fn sequenced_report_from_store(
    view: ExecutionView<'_>,
    store: &dyn EventLogStore,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    job: JobId,
    seq: JobReportSeq,
    digest: WorkerReportDigest,
) -> HeldReport {
    let stored = store.job_report_cursor(job);
    classify_sequenced_number_record(
        view,
        stored,
        &|id| lookup_report_metadata(store, in_memory_metadata, id),
        job,
        seq,
        digest,
    )
}

pub(super) fn sequenced_report<Item: ContextItemBytes, S: EventLogStore>(
    persisted: &PersistedState<S>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    report: &WorkerReport<Item>,
    seq: JobReportSeq,
) -> HeldReport {
    sequenced_report_from_store(
        persisted.view(),
        persisted.store(),
        in_memory_metadata,
        report.job_id(),
        seq,
        compute_worker_report_digest(report),
    )
}

pub(super) fn reused_number_job(held: HeldReport, job: JobId) -> Option<JobId> {
    match held.fate(false) {
        HeldReportFate::ForgetReused(_) => Some(job),
        HeldReportFate::Queue
        | HeldReportFate::LeaveHeld
        | HeldReportFate::ForgetProcessed
        | HeldReportFate::ForgetUsed(_)
        | HeldReportFate::ForgetCapped => None,
    }
}

pub(super) fn job_with_reused_number<
    Item: Clone + ContextItemBytes,
    S: EventLogStore,
    W: WorkerPort<Item>,
>(
    persisted: &PersistedState<S>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    worker: &W,
) -> Option<JobId> {
    let report = worker.unacknowledged_report().map(normalize_worker_report)?;
    let seq = worker.unacknowledged_report_seq()?;
    let held = sequenced_report(persisted, in_memory_metadata, &report, seq);
    reused_number_job(held, report.job_id())
}

pub(super) fn queue_held_report<Item: PartialEq>(
    pending_reports: &mut VecDeque<PendingWorkerReport<Item>>,
    held: PendingWorkerReport<Item>,
) {
    if !pending_reports
        .iter()
        .any(|pending| (&pending.report, pending.seq) == (&held.report, held.seq))
    {
        pending_reports.push_back(held);
    }
}

pub(super) fn compute_worker_report_cursors(
    view: ExecutionView<'_>,
    store: &dyn EventLogStore,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    reused: Option<JobId>,
) -> BTreeMap<JobId, JobReportCursor> {
    let mut counts: BTreeMap<JobId, u64> = BTreeMap::new();
    for accepted in view.event_log().accepted() {
        if let Fact::JobSubmitted { job, .. } = accepted.payload() {
            let _ = counts.entry(*job).or_insert(0);
        }
        if *accepted.id().producer() == WORKER_PRODUCER.as_u16()
            && let Some(job) = fact_worker_report_job(accepted.payload())
        {
            let stored = lookup_report_metadata(store, in_memory_metadata, accepted.id())
                .unwrap_or_default();
            if may_have_number(stored.report_digest.is_some(), stored.job_report_cursor.is_some()) {
                let _ = counts.entry(job).and_modify(|count| *count = count.saturating_add(1));
            }
        }
    }
    let mut cursors = ReportCursors::with_max_records(0);
    for (job, cursor) in store.job_report_cursors() {
        cursors.advance(job, cursor);
    }
    for (job, count) in counts {
        cursors.rebuild(job, count);
    }
    let mut map = cursors.to_map();
    if let Some(reused_job) = reused {
        let _ = map.remove(&reused_job);
    }
    map
}

pub(super) fn restore_worker_report_cursors<
    Item: Clone + ContextItemBytes,
    S: EventLogStore,
    W: WorkerPort<Item>,
>(
    persisted: &PersistedState<S>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    worker: &mut W,
) {
    let reused = job_with_reused_number(persisted, in_memory_metadata, &*worker);
    for (job, cursor) in compute_worker_report_cursors(
        persisted.view(),
        persisted.store(),
        in_memory_metadata,
        reused,
    ) {
        worker.restore_job_report_cursor(job, cursor);
    }
}

pub(super) fn next_phase_for_job_fact(fact: &Fact, target_job: JobId) -> Option<JobPhase> {
    match fact {
        Fact::JobCreated { job, .. } if *job == target_job => Some(JobPhase::Created),
        Fact::JobRetried { replacement, .. } if *replacement == target_job => {
            Some(JobPhase::Created)
        }
        Fact::JobSubmitted { job, .. } if *job == target_job => Some(JobPhase::Submitted),
        Fact::JobRunning { job, .. } if *job == target_job => Some(JobPhase::Running),
        Fact::JobInDoubt { job, .. } if *job == target_job => Some(JobPhase::InDoubt),
        Fact::CancelAcknowledged { job, .. } if *job == target_job => {
            Some(JobPhase::CancelObserved)
        }
        Fact::JobSucceeded { job, .. } if *job == target_job => Some(JobPhase::Succeeded),
        Fact::JobFailed { job, .. } if *job == target_job => Some(JobPhase::Failed),
        Fact::JobCancelled { job, .. } if *job == target_job => Some(JobPhase::Cancelled),
        Fact::JobRetried { superseded, .. } if *superseded == target_job => Some(JobPhase::Retried),
        _ => None,
    }
}

pub(super) fn phase_before_fact_for_job(
    accepted: &[Accepted<Fact>],
    target_job: JobId,
    target_idx: usize,
) -> Option<JobPhase> {
    let mut phase = None;
    for ev in accepted.iter().take(target_idx) {
        if let Some(next) = next_phase_for_job_fact(ev.payload(), target_job) {
            phase = Some(next);
        }
    }
    phase
}

pub(super) fn last_phase_change(
    accepted: &[Accepted<Fact>],
    job: JobId,
) -> Option<&Accepted<Fact>> {
    accepted.iter().rev().find(|event| next_phase_for_job_fact(event.payload(), job).is_some())
}

pub(super) fn last_phase_transition_for_job(
    accepted: &[Accepted<Fact>],
    target_job: JobId,
) -> Option<(JobPhase, JobPhase)> {
    let mut prev = None;
    let mut last = None;
    for ev in accepted {
        if let Some(next) = next_phase_for_job_fact(ev.payload(), target_job) {
            if let Some(before) = prev {
                last = Some((before, next));
            }
            prev = Some(next);
        }
    }
    last
}

/// Let `worker` forget `report`. This is the only call of [`WorkerPort::acknowledge_report`]
/// by the coordinator, and `settled` shows that the report was dealt with before.
pub(super) fn acknowledge<Item, W: WorkerPort<Item>>(
    worker: &mut W,
    report: &WorkerReport<Item>,
    _settled: Settled,
) {
    worker.acknowledge_report(report.job_id());
}

pub(super) fn next_cursor_for<Item>(
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
) -> Option<(JobId, JobReportCursor)> {
    seq.map(|s| (report.job_id(), JobReportCursor::after_consumed(s)))
}

pub(super) fn build_accepted_report_metadata<Item: ContextItemBytes>(
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
    resolved_pattern: Option<(PatternId, PatternVersion)>,
) -> AcceptedReportMetadata {
    let report_digest = Some(compute_worker_report_digest(report));
    let (expansion_identity, resolved_pattern, succeeded_outcome) = match report {
        WorkerReport::Succeeded { outcome, expansion, .. } => (
            Some(ExpansionProposalIdentity::from_proposal(expansion.as_ref())),
            resolved_pattern,
            Some(*outcome),
        ),
        _ => (None, None, None),
    };
    AcceptedReportMetadata {
        report_digest,
        expansion_identity,
        resolved_pattern,
        succeeded_outcome,
        job_report_cursor: next_cursor_for(report, seq),
    }
}

type DeriveEffectiveInputFn<'a, Item> =
    &'a dyn Fn(
        JobId,
        &ContextStore<Item>,
    ) -> Result<symbiote_context::EffectiveInput<CapabilityId, Item>, KernelError>;

type ResolveExactPatternFn<'a> =
    &'a dyn Fn(&PatternId, PatternVersion) -> Option<WorkflowNet<CapabilityId, GuardTag>>;

#[expect(
    clippy::too_many_arguments,
    reason = "internal recovery helper matching persisted JobSucceeded/ValidationRejected facts"
)]
pub(super) fn is_succeeded_report_already_persisted<Item: Clone + Eq + Hash + ContextItemBytes>(
    view: ExecutionView<'_>,
    lookup_metadata: &dyn Fn(EventId) -> Option<AcceptedReportMetadata>,
    resolve_proposal: &dyn Fn(&ExpansionProposal) -> Option<WorkflowNet<CapabilityId, GuardTag>>,
    resolve_exact_pattern: ResolveExactPatternFn<'_>,
    derive_input: DeriveEffectiveInputFn<'_, Item>,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    report: &WorkerReport<Item>,
    report_digest: WorkerReportDigest,
    job: JobId,
    outcome: GuardTag,
    context_delta: &[Item],
    expansion: Option<&ExpansionProposal>,
) -> bool {
    let accepted = view.event_log().accepted();
    let expected_identity = ExpansionProposalIdentity::from_proposal(expansion);
    let recorded_metadata =
        |ev_id: EventId| lookup_metadata(ev_id).or_else(|| in_memory_metadata.get(&ev_id).cloned());
    accepted.iter().enumerate().any(|(idx, ev)| {
        if *ev.id().producer() != WORKER_PRODUCER.as_u16() {
            return false;
        }
        match ev.payload() {
            Fact::JobSucceeded {
                job: persisted_job,
                outcome: persisted_outcome,
                output_context_id,
                proposed_expansion,
                ..
            } => {
                if *persisted_job != job || *persisted_outcome != outcome {
                    return false;
                }
                if in_memory_reports.get(&ev.id()).is_some_and(|orig| orig != report) {
                    return false;
                }
                let meta = recorded_metadata(ev.id());
                if let Some(meta) = meta.as_ref()
                    && (meta
                        .expansion_identity
                        .as_ref()
                        .is_some_and(|recorded| *recorded != expected_identity)
                        || meta.report_digest.is_some_and(|recorded| recorded != report_digest))
                {
                    return false;
                }
                let expansion_matches = match (expansion, proposed_expansion) {
                    (None, None) => true,
                    (Some(ExpansionProposal::Inline(wf)), Some(persisted_wf)) => {
                        meta.as_ref().is_none_or(|m| m.resolved_pattern.is_none())
                            && wf == persisted_wf
                    }
                    (
                        Some(proposal @ ExpansionProposal::PatternRef { id, version }),
                        Some(persisted_wf),
                    ) => {
                        if let Some((resolved_id, resolved_ver)) =
                            meta.as_ref().and_then(|m| m.resolved_pattern.as_ref())
                        {
                            resolved_id == id
                                && version.is_none_or(|v| v == *resolved_ver)
                                && resolve_exact_pattern(resolved_id, *resolved_ver).as_ref()
                                    == Some(persisted_wf)
                        } else {
                            resolve_proposal(proposal).as_ref() == Some(persisted_wf)
                        }
                    }
                    _ => false,
                };
                if !expansion_matches {
                    return false;
                }
                let Ok(input) = derive_input(job, contexts) else {
                    return false;
                };
                let Ok(expected_ctx) = input.context().extend(context_delta) else {
                    return false;
                };
                contexts.get(*output_context_id) == Some(&expected_ctx)
            }
            Fact::JobFailed {
                job: persisted_job, reason: FailureKind::ValidationRejected, ..
            } => {
                *persisted_job == job
                    && phase_before_fact_for_job(accepted, job, idx) == Some(JobPhase::Running)
                    && in_memory_reports.get(&ev.id()) == Some(report)
            }
            _ => false,
        }
    })
}

pub(super) fn is_unacknowledged_report_already_persisted<
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    report: &WorkerReport<Item>,
) -> bool {
    is_unacknowledged_report_already_persisted_dyn(
        persisted.view(),
        &|ev_id| persisted.store().accepted_report_metadata(ev_id),
        &|proposal| proposal.resolve(catalog),
        &|id, ver| catalog.get(id, ver).map(|pat| pat.workflow().clone()),
        &|job, ctxs| persisted.derive_effective_input(job, ctxs),
        contexts,
        in_memory_metadata,
        in_memory_reports,
        report,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal recovery helper dispatches report variants without S/P monomorphization"
)]
pub(super) fn is_unacknowledged_report_already_persisted_dyn<
    Item: Clone + Eq + Hash + ContextItemBytes,
>(
    view: ExecutionView<'_>,
    lookup_metadata: &dyn Fn(EventId) -> Option<AcceptedReportMetadata>,
    resolve_proposal: &dyn Fn(&ExpansionProposal) -> Option<WorkflowNet<CapabilityId, GuardTag>>,
    resolve_exact_pattern: ResolveExactPatternFn<'_>,
    derive_input: DeriveEffectiveInputFn<'_, Item>,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    report: &WorkerReport<Item>,
) -> bool {
    let accepted = view.event_log().accepted();
    let report_digest = compute_worker_report_digest(report);
    let recorded_metadata =
        |ev_id: EventId| lookup_metadata(ev_id).or_else(|| in_memory_metadata.get(&ev_id).cloned());
    match report {
        WorkerReport::CancelAcknowledged { job, cancel_event } => {
            view.cancel_requested_event(*job) == Some(*cancel_event) && accepted.iter().any(|ev| {
                *ev.id().producer() == WORKER_PRODUCER.as_u16()
                    && matches!(ev.payload(), Fact::CancelAcknowledged { job: j, .. } if j == job)
            })
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            is_succeeded_report_already_persisted(
                view,
                lookup_metadata,
                resolve_proposal,
                resolve_exact_pattern,
                derive_input,
                contexts,
                in_memory_metadata,
                in_memory_reports,
                report,
                report_digest,
                *job,
                *outcome,
                context_delta,
                expansion.as_ref(),
            )
        }
        WorkerReport::NotDone { job } => accepted.iter().any(|ev| {
            matches!(ev.payload(), Fact::JobFailed { job: j, reason: FailureKind::CapabilityError, .. } if j == job)
                && recorded_metadata(ev.id()).is_some_and(|meta| meta.is_not_done(*job))
        }),
        WorkerReport::Failed { job, reason: FailureKind::Cancelled } => accepted.iter().any(|ev| {
            *ev.id().producer() == WORKER_PRODUCER.as_u16()
                && matches!(ev.payload(), Fact::JobCancelled { job: j, .. } if j == job)
                && in_memory_reports.get(&ev.id()).is_none_or(|orig| orig == report)
        }),
        WorkerReport::Failed { job, reason: FailureKind::ValidationRejected } => {
            accepted.iter().any(|ev| {
                *ev.id().producer() == WORKER_PRODUCER.as_u16()
                    && matches!(
                        ev.payload(),
                        Fact::JobFailed { job: j, reason: FailureKind::ValidationRejected, .. }
                            if j == job
                    )
                    && (in_memory_reports.get(&ev.id()) == Some(report)
                        || (in_memory_reports.get(&ev.id()).is_none()
                            && recorded_metadata(ev.id()).is_some_and(|meta| {
                                meta.expansion_identity.is_none()
                                    && meta.succeeded_outcome.is_none()
                                    && meta.report_digest == Some(report_digest)
                            })))
            })
        }
        WorkerReport::Failed { job, reason } => accepted.iter().any(|ev| {
            *ev.id().producer() == WORKER_PRODUCER.as_u16()
                && matches!(
                    ev.payload(),
                    Fact::JobFailed { job: j, reason: r, .. } if j == job && r == reason
                )
                && in_memory_reports.get(&ev.id()).is_none_or(|orig| orig == report)
                && recorded_metadata(ev.id()).is_none_or(|meta| {
                    meta.expansion_identity.is_none()
                        && meta.succeeded_outcome.is_none()
                        && meta.report_digest.is_none_or(|d| d == report_digest)
                })
        }),
        WorkerReport::Started { job } => {
            view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::Running)
                && last_phase_transition_for_job(accepted, *job)
                    == Some((JobPhase::Submitted, JobPhase::Running))
        }
        WorkerReport::Reconciled { job } => {
            view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::Running)
                && last_phase_transition_for_job(accepted, *job)
                    == Some((JobPhase::InDoubt, JobPhase::Running))
        }
        WorkerReport::RetryEvidence { job, evidence } => {
            // A held unsequenced report does not identify which doubt episode it answered.
            // If the job already has equal recorded evidence from any doubt, treat the held
            // report as already recorded so stale evidence cannot authorize a later doubt.
            accepted.iter().any(|event| {
                matches!(
                    event.payload(),
                    Fact::RetryEvidenceRecorded { job: j, evidence: e, .. }
                        if j == job && e == evidence
                )
            })
        }
        // `HeldReport::Doubt` decides about `InDoubt` before this helper runs.
        // The log cannot match an unsequenced refusal or late notification, so those are
        // processed again unless a cap drops them (`WorkerReport` documents why).
        WorkerReport::InDoubt { .. } | WorkerReport::LateNotification { .. } => false,
    }
}

pub(super) fn is_capped_late_notification<Item>(
    view: ExecutionView<'_>,
    report: &WorkerReport<Item>,
) -> bool {
    let WorkerReport::LateNotification { job, .. } = report else {
        return false;
    };
    let Some((record, count)) = view.job(*job).zip(view.late_notification_count(*job)) else {
        return false;
    };
    matches!(record.phase(), JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
        && (!count.can_record()
            || view
                .session_late_notification_count_for(record.session_id)
                .is_some_and(|session_count| !session_count.can_record()))
}

pub(super) fn is_capped_retry_evidence<Item>(
    view: ExecutionView<'_>,
    report: &WorkerReport<Item>,
) -> bool {
    let WorkerReport::RetryEvidence { job, .. } = report else {
        return false;
    };
    let Some(record) = view.job(*job) else {
        return false;
    };
    if record.phase() != JobPhase::InDoubt {
        return false;
    }
    if record.is_cancel_requested() {
        return true;
    }
    view.retry_evidence_count(*job).is_some_and(|count| !count.can_record())
}

pub(super) fn is_capped_droppable_report<Item>(
    view: ExecutionView<'_>,
    report: &WorkerReport<Item>,
) -> bool {
    is_capped_late_notification(view, report) || is_capped_retry_evidence(view, report)
}

pub(super) enum UnackedReconcileOutcome<Item> {
    None,
    AcknowledgedPersisted(JobId),
    DroppedCapped(JobId),
    RetainedUnresolved(PendingWorkerReport<Item>),
}

pub(super) fn max_stored_refusals(stored_refusals: &BTreeMap<JobId, u32>) -> usize {
    stored_refusals.values().max().map_or(0, |&count| count as usize)
}

pub(super) fn coordinator_refusal_room(
    stored_refusals: &BTreeMap<JobId, u32>,
    view: ExecutionView<'_>,
    job: JobId,
) -> RefusalRoom {
    let log = view.event_log();
    refusal_room(
        stored_refusals.get(&job).copied().unwrap_or(0),
        log.rejected().len(),
        log.max_events().as_usize(),
    )
}

pub(super) fn record_stored_refusal(
    stored_refusals: &mut BTreeMap<JobId, u32>,
    job: JobId,
    reason: &ReportRefusalReason,
) {
    if !matches!(
        reason,
        ReportRefusalReason::RepeatedAcceptedId(_) | ReportRefusalReason::RepeatedRejectedId(_)
    ) {
        let count = stored_refusals.entry(job).or_insert(0);
        *count = count.saturating_add(1);
    }
}

pub(super) fn merge_worker_cursor(
    stored: Option<JobReportCursor>,
    next: JobReportCursor,
) -> JobReportCursor {
    stored.map_or(next, |stored| stored.max_cursor(next))
}

pub(super) fn drop_report_disposition(
    job: JobId,
    held: HeldReport,
    capped: bool,
) -> Option<SettledReport> {
    match held.fate(capped) {
        HeldReportFate::Queue | HeldReportFate::LeaveHeld => None,
        HeldReportFate::ForgetReused(seq) => {
            Some(SettledReport::Processed(TickOutcome::ReportDropped {
                job,
                cause: ReportDropCause::NumberUsed { seq, other_recorded: true },
            }))
        }
        HeldReportFate::ForgetUsed(seq) => {
            Some(SettledReport::Processed(TickOutcome::ReportDropped {
                job,
                cause: ReportDropCause::NumberUsed { seq, other_recorded: false },
            }))
        }
        HeldReportFate::ForgetProcessed | HeldReportFate::ForgetCapped => {
            Some(SettledReport::Dropped)
        }
    }
}

pub(super) fn unsequenced_report_waits_in_queue<Item: PartialEq>(
    report: &WorkerReport<Item>,
    pending_reports: &VecDeque<PendingWorkerReport<Item>>,
) -> bool {
    matches!(report, WorkerReport::RetryEvidence { .. } | WorkerReport::InDoubt { .. })
        && pending_reports.iter().any(|pending| pending.seq.is_none() && pending.report == *report)
}

pub(super) fn in_doubt_held_report(view: ExecutionView<'_>, job: JobId) -> HeldReport {
    // If the coordinator marked the job in doubt, the log does not prove the worker
    // already reported it, so keep the worker report for explicit refusal recording.
    let last = last_phase_change(view.event_log().accepted(), job);
    HeldReport::Doubt {
        in_doubt: last.is_some_and(|event| matches!(event.payload(), Fact::JobInDoubt { .. })),
        by_worker: last.is_some_and(|event| *event.id().producer() == WORKER_PRODUCER.as_u16()),
    }
}

pub(super) fn is_capped_numbered_behind_pending<Item>(
    report_job: JobId,
    seq: Option<JobReportSeq>,
    pending_reports: &VecDeque<PendingWorkerReport<Item>>,
) -> bool {
    seq.is_some() && pending_reports.iter().any(|older| older.report.job_id() == report_job)
}

pub(super) fn reconcile_persisted_unacknowledged_report<
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
    W: WorkerPort<Item>,
>(
    persisted: &mut PersistedState<S>,
    catalog: &P,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    pending_reports: &VecDeque<PendingWorkerReport<Item>>,
    worker: &mut W,
) -> Result<UnackedReconcileOutcome<Item>, RuntimeError> {
    let Some(report) = worker.unacknowledged_report() else {
        return Ok(UnackedReconcileOutcome::None);
    };
    let report = normalize_worker_report(report);
    let seq = worker.unacknowledged_report_seq();
    let held = if let Some(seq) = seq {
        sequenced_report(persisted, in_memory_metadata, &report, seq)
    } else if unsequenced_report_waits_in_queue(&report, pending_reports) {
        HeldReport::WaitsInQueue
    } else if let WorkerReport::InDoubt { job } = report {
        in_doubt_held_report(persisted.view(), job)
    } else {
        HeldReport::Unsequenced {
            recorded: is_unacknowledged_report_already_persisted(
                persisted,
                catalog,
                contexts,
                in_memory_metadata,
                in_memory_reports,
                &report,
            ),
        }
    };
    let outcome = match held.fate(is_capped_droppable_report(persisted.view(), &report)) {
        HeldReportFate::LeaveHeld => return Ok(UnackedReconcileOutcome::None),
        // The next tick settles a reused-number report and reports `TickOutcome::ReportDropped`.
        HeldReportFate::Queue | HeldReportFate::ForgetReused(_) => {
            return Ok(UnackedReconcileOutcome::RetainedUnresolved(PendingWorkerReport::new(
                report,
                seq,
                ReportOrigin::Held,
            )));
        }
        HeldReportFate::ForgetProcessed | HeldReportFate::ForgetUsed(_) => {
            UnackedReconcileOutcome::AcknowledgedPersisted(report.job_id())
        }
        // A capped numbered report waits behind older pending reports for the same job so it
        // cannot advance the cursor past them.
        HeldReportFate::ForgetCapped
            if is_capped_numbered_behind_pending(report.job_id(), seq, pending_reports) =>
        {
            return Ok(UnackedReconcileOutcome::RetainedUnresolved(PendingWorkerReport::new(
                report,
                seq,
                ReportOrigin::Held,
            )));
        }
        HeldReportFate::ForgetCapped => UnackedReconcileOutcome::DroppedCapped(report.job_id()),
    };
    let settled = persisted.settle_without_event(&report, seq)?;
    acknowledge(worker, &report, settled);
    Ok(outcome)
}
