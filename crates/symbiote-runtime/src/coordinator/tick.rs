//! Coordinator tick loop, worker-report settlement, structural transitions, and job dispatch.

use core::hash::Hash;

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::{ContextError, ContextItemBytes};
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, CompositeEntryRejectionReason, ExecutionView, Fact, FailureKind, JobId,
    JobPhase, KernelError, ReadyTransition, SessionStatus, UnmatchedDataToken,
};
use symbiote_petri::GuardTag;
use symbiote_scheduler::{
    DiagnosisDisposition, Ranker, SessionDisposition, plan_diagnosis, plan_submissions,
};

#[cfg(doc)]
use super::MAX_CANCEL_TERMINAL_WAIT_MILLIS;
use super::ownership_witness::UnownedJobWitness;
use super::persisted::{PersistErrorOrigin, PersistedOutcome, Settled};
use super::reconcile::{
    UnackedReconcileOutcome, acknowledge, build_accepted_report_metadata,
    check_cancel_terminal_overdue, collect_cancel_observed_jobs, collect_recovered_active_jobs,
    coordinator_refusal_room, drop_report_disposition, fence_worker_job,
    find_expired_cancel_observed_job, is_capped_droppable_report, job_with_reused_number,
    merge_worker_cursor, next_cursor_for, queue_held_report,
    reconcile_persisted_unacknowledged_report, record_cancel_terminal_deadline,
    record_stored_refusal, record_watched_job, recovered_reconcile_command,
    redeliver_outstanding_cancels, restore_worker_report_cursors, sequenced_report,
};
use super::report_translate::{normalize_worker_report, translate_worker_report};
use super::{
    COORDINATOR_PRODUCER, Coordinator, MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK,
    PendingWorkerReport, ReportDropCause, ReportRefusalReason, RuntimeError, SettledReport,
    TickOutcome,
};
use crate::artifact_store::ArtifactStore;
use crate::domain::{DiagnosedTickOutcome, TickDiagnosisInput, TickMode, diagnose_tick_outcome};
use crate::env::RuntimeEnv;
use crate::event_store::{ContextStoreSink, EventLogStore, StoreError};
use crate::held_report::HeldReport;
use crate::refusal_limit::{RefusalLimit, RefusalRoom};
#[cfg(doc)]
use crate::worker::WorkerReport;
use crate::worker::{CancelSignal, DispatchedJob, WorkerPort};

impl<Item, S, P, W, E, R, C, A> Coordinator<Item, S, P, W, E, R, C, A>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    R: Ranker,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    /// Execute one deterministic coordination tick.
    ///
    /// Follows strict step priority (emitting at most one accepted `Fact` per tick):
    /// 0. Flush any pending dispatch failure recorded after a rejected [`WorkerPort::dispatch`]
    ///    via [`Command::ReportFailure`] with [`FailureKind::CapabilityError`].
    /// 1. Poll one [`WorkerReport`] via [`WorkerPort::poll_durable_report`], acknowledging
    ///    and dropping up to [`MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK`] excess
    ///    capped terminal-job late notifications without touching the `EventLog`, then
    ///    admitting or refusing the next report cleanly and acknowledging via
    ///    [`WorkerPort::acknowledge_report`] only after persistence.
    /// 2. Reconcile any recovered `Submitted`, `Running`, or `CancelObserved` `Job` whose
    ///    [`WorkerPort::job_ownership`] reports [`crate::WorkerJobOwnership::Unknown`] via
    ///    [`Command::MarkInDoubt`] (`Submitted` or `Running`, preserving any durable
    ///    `deadline_epoch_ms` on `JobRecord` and keeping scheduler capacity occupied even
    ///    past deadline expiry because wall-clock expiry does not prove physical stop) or
    ///    [`Command::ReportFailure`] with [`FailureKind::Cancelled`] (`CancelObserved`);
    ///    then terminate any live `CancelObserved` `Job` whose durable `bounding_deadline`
    ///    has been reached according to [`WorkerPort::current_epoch_millis`] via
    ///    [`Command::ReportFailure`] with [`FailureKind::TimedOut`].
    /// 3. Admit an admissible pending `Splice` under the next strictly greater `RevisionId`,
    ///    or reject an inadmissible pending `Splice` once via [`Command::RejectSplice`].
    /// 4. Exit one ready child composite `ScopeInstance`.
    /// 5. Enter one ready composite `Transition` with joined `Dependency` `Context`,
    ///    or reject composite entry once via [`Command::RejectCompositeEntry`] when
    ///    the joined `Dependency` `Context` exceeds `MAX_CONTEXT_ITEMS`.
    /// 6. Materialize one ready atomic `Transition` as a `Created` `Job`.
    /// 7. Run [`plan_submissions`] to submit and dispatch the highest-ranked `Created` `Job`,
    ///    or report `Blocked`, `Stuck`, `Completed`, or `Idle`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when persistence, identifier allocation, context
    /// derivation, or worker dispatch fails, or [`RuntimeError::CancelTerminalOverdue`]
    /// when a tick makes no progress and a `CancelObserved` `Job` exceeds
    /// [`MAX_CANCEL_TERMINAL_WAIT_MILLIS`].
    pub fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
        if self.persisted.view().steering_state().is_paused() {
            return self.tick_drain_only();
        }
        let outcome = match self.tick_before_submission()? {
            Some(outcome) => outcome,
            None => self.schedule_or_diagnose()?,
        };
        check_cancel_terminal_overdue(
            self.persisted.view(),
            &mut self.cancel_terminal_deadlines,
            self.worker.current_epoch_millis(),
            outcome,
        )
    }

    /// Execute one deterministic coordination tick in drain-only mode.
    ///
    /// Processes pending dispatch failures, worker reports, orphan reconciliation,
    /// pending `Splice` resolution, composite scope exits/entries, and ready atomic
    /// transition materialization without submitting or dispatching any new `Created`
    /// `Job`s.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when persistence, identifier allocation, context
    /// derivation, or worker binding validation fails, or
    /// [`RuntimeError::CancelTerminalOverdue`] under the same condition as [`Self::tick`].
    pub fn tick_drain_only(&mut self) -> Result<TickOutcome, RuntimeError> {
        let outcome = match self.tick_before_submission()? {
            Some(outcome) => outcome,
            None => self.diagnose_without_mutation(),
        };
        check_cancel_terminal_overdue(
            self.persisted.view(),
            &mut self.cancel_terminal_deadlines,
            self.worker.current_epoch_millis(),
            outcome,
        )
    }

    /// Execute one deterministic coordination tick under the explicit [`TickMode`].
    ///
    /// Delegates to [`Self::tick`] for [`TickMode::Normal`] and
    /// [`Self::tick_drain_only`] for [`TickMode::DrainOnly`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when persistence, identifier allocation, context
    /// derivation, worker binding validation, or worker dispatch fails.
    pub fn tick_with_mode(&mut self, mode: TickMode) -> Result<TickOutcome, RuntimeError> {
        if mode.allows_job_submission() { self.tick() } else { self.tick_drain_only() }
    }

    fn tick_before_submission(&mut self) -> Result<Option<TickOutcome>, RuntimeError> {
        self.verify_or_bind_current_worker()?;
        let mut dropped_capped = self.sync_worker_after_mut()?;

        if let Some(job) = self.pending_dispatch_failure {
            let accepted = self.apply_coordinator_command(Command::ReportFailure {
                job,
                reason: FailureKind::CapabilityError,
            })?;
            self.pending_dispatch_failure = None;
            return Ok(Some(TickOutcome::Progressed(accepted)));
        }

        let mut skip_orphan_sweep = false;
        loop {
            if self.pending_reports.is_empty()
                && let Some(polled) = self.worker.poll_durable_report().map(normalize_worker_report)
            {
                let seq = self.worker.unacknowledged_report_seq();
                self.pending_reports.push_back(PendingWorkerReport::new(polled, seq, false));
            }
            match self.settle_front_report()? {
                None => break,
                Some(SettledReport::Processed(outcome)) => return Ok(Some(outcome)),
                Some(SettledReport::Dropped) => {}
            }
            dropped_capped += 1;
            if dropped_capped >= MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                let diagnosis = self.diagnose_without_mutation();
                if diagnosis == TickOutcome::Idle && self.has_ready_structural_work() {
                    skip_orphan_sweep = true;
                    break;
                }
                return Ok(Some(diagnosis));
            }
        }

        if !skip_orphan_sweep && let Some((witness, command)) = self.next_unowned_recovered_job() {
            let job = witness.into_job();
            let accepted = self.apply_coordinator_command(command)?;
            let _ = self.recovered_jobs.remove(&job);
            return Ok(Some(TickOutcome::Progressed(accepted)));
        }

        if !skip_orphan_sweep && let Some(outcome) = self.reconcile_expired_cancel_observed_job()? {
            return Ok(Some(outcome));
        }

        if let Some(outcome) = self.drain_cancelled_session_job()? {
            return Ok(Some(outcome));
        }

        if let Some((scope, source_result_event)) =
            self.persisted.view().pending_expansions().into_iter().next()
        {
            let view = self.persisted.view();
            let admissible_revision = view
                .pending_splice_admissibility(scope, source_result_event)
                .filter(|admissibility| admissibility.is_admissible())
                .and_then(|_| view.highest_revision().next());
            return match admissible_revision {
                Some(new_revision) => self
                    .apply_coordinator_command(Command::AdmitSplice {
                        scope,
                        source_result_event,
                        new_revision,
                    })
                    .map(|accepted| Some(TickOutcome::Progressed(accepted))),
                None => self
                    .apply_coordinator_command(Command::RejectSplice { scope, source_result_event })
                    .map(|accepted| Some(TickOutcome::Progressed(accepted))),
            };
        }

        if let Some((child_scope, exit_token_index)) =
            self.persisted.view().ready_composite_exits().into_iter().next()
        {
            return self
                .apply_coordinator_command(Command::ExitComposite { child_scope, exit_token_index })
                .map(|accepted| Some(TickOutcome::Progressed(accepted)));
        }

        if let Some(ready) = self.persisted.view().ready_composite_entries().into_iter().next() {
            return self.enter_ready_composite(ready).map(Some);
        }

        if let Some(ready) = self.persisted.view().ready_atomic_transitions().into_iter().next() {
            return self.materialize_ready_atomic(ready).map(Some);
        }

        Ok(None)
    }

    fn materialize_ready_atomic(
        &mut self,
        ready: ReadyTransition,
    ) -> Result<TickOutcome, RuntimeError> {
        self.ensure_event_log_capacity()?;
        self.env.next_job_id().map_err(RuntimeError::Env).and_then(|job| {
            self.apply_coordinator_command(Command::CreateJob {
                scope: ready.scope,
                job,
                transition: ready.transition,
                selected_indices: ready.selected_indices,
            })
            .map(TickOutcome::Progressed)
        })
    }

    fn sync_worker_after_mut(&mut self) -> Result<usize, RuntimeError> {
        if !self.needs_cancel_redelivery {
            return Ok(0);
        }
        for pending in &mut self.pending_reports {
            pending.worker_mutated = true;
            pending.reconcile_ownership = true;
        }
        redeliver_outstanding_cancels(self.persisted.view(), &mut self.worker);
        restore_worker_report_cursors(
            &self.persisted,
            &self.persisted_report_metadata,
            &mut self.worker,
        );
        let dropped = match reconcile_persisted_unacknowledged_report(
            &mut self.persisted,
            &self.catalog,
            &self.contexts,
            &self.persisted_report_metadata,
            &self.persisted_reports,
            &self.pending_reports,
            &mut self.worker,
        )? {
            UnackedReconcileOutcome::DroppedCapped(job) => {
                self.watch_job(job);
                1
            }
            UnackedReconcileOutcome::AcknowledgedPersisted(job) => {
                self.watch_job(job);
                0
            }
            UnackedReconcileOutcome::RetainedUnresolved { report, seq } => {
                queue_held_report(
                    &mut self.pending_reports,
                    PendingWorkerReport::new(report, seq, true),
                );
                0
            }
            UnackedReconcileOutcome::None => 0,
        };
        let view = self.persisted.view();
        if self.worker_replaced_fresh {
            for job in collect_recovered_active_jobs(view) {
                let _ = self.recovered_jobs.insert(job);
            }
            self.worker_replaced_fresh = false;
        }
        self.owned_jobs.retain(|job| recovered_reconcile_command(view, *job).is_some());
        let mut lost_ownership = Vec::new();
        for &job in &self.owned_jobs {
            if !self.worker.job_ownership(job).is_owned() {
                lost_ownership.push(job);
            }
        }
        for job in lost_ownership {
            let _ = self.owned_jobs.remove(&job);
            let _ = self.recovered_jobs.insert(job);
        }
        let now = self.worker.current_epoch_millis();
        for job in collect_cancel_observed_jobs(view) {
            let _ = self.recovered_jobs.insert(job);
            record_cancel_terminal_deadline(&mut self.cancel_terminal_deadlines, job, now);
        }
        self.needs_cancel_redelivery = false;
        Ok(dropped)
    }

    fn next_unowned_recovered_job(&mut self) -> Option<(UnownedJobWitness, Command)> {
        let view = self.persisted.view();
        self.recovered_jobs.retain(|job| recovered_reconcile_command(view, *job).is_some());
        self.recovered_jobs.iter().copied().find_map(|job| {
            let witness = UnownedJobWitness::probe(job, self.worker.job_ownership(job)).ok()?;
            recovered_reconcile_command(view, job).map(|cmd| (witness, cmd))
        })
    }

    fn reconcile_expired_cancel_observed_job(
        &mut self,
    ) -> Result<Option<TickOutcome>, RuntimeError> {
        let Some(now) = self.worker.current_epoch_millis() else {
            return Ok(None);
        };
        let Some(job) = find_expired_cancel_observed_job(self.persisted.view(), now) else {
            return Ok(None);
        };
        let accepted = self.apply_coordinator_command(Command::ReportFailure {
            job,
            reason: FailureKind::TimedOut,
        })?;
        let _ = self.recovered_jobs.remove(&job);
        let _ = self.cancel_terminal_deadlines.remove(&job);
        let _ = self.owned_jobs.remove(&job);
        fence_worker_job(self.persisted.view(), &mut self.worker, job);
        Ok(Some(TickOutcome::Progressed(accepted)))
    }

    fn drain_cancelled_session_job(&mut self) -> Result<Option<TickOutcome>, RuntimeError> {
        let next_action = {
            let view = self.persisted.view();
            view.sessions().into_iter().filter(|s| s.status == SessionStatus::Cancelled).find_map(
                |s| {
                    view.session_open_jobs(s.session_id).into_iter().find_map(|job_id| {
                        view.job(job_id).and_then(|rec| match rec.phase() {
                            JobPhase::Created => Some((job_id, false)),
                            JobPhase::Submitted | JobPhase::Running
                                if !rec.is_cancel_requested() =>
                            {
                                Some((job_id, true))
                            }
                            _ => None,
                        })
                    })
                },
            )
        };
        let Some((job, request_cancel)) = next_action else {
            return Ok(None);
        };
        if request_cancel {
            self.apply_coordinator_command(Command::RequestCancel { job }).map(|accepted| {
                self.worker.send_cancel(job, CancelSignal::Requested(accepted.id()));
                Some(TickOutcome::Progressed(accepted))
            })
        } else {
            self.apply_coordinator_command(Command::ReportFailure {
                job,
                reason: FailureKind::Cancelled,
            })
            .map(|accepted| Some(TickOutcome::Progressed(accepted)))
        }
    }

    /// Settle the oldest pending report, if there is one.
    ///
    /// This is the only place that takes a report out of the queue. The functions that settle
    /// it borrow it, so none of them can lose it, and after any error it is in front again.
    fn settle_front_report(&mut self) -> Result<Option<SettledReport>, RuntimeError> {
        let Some(mut pending) = self.pending_reports.pop_front() else {
            return Ok(None);
        };
        let settled = self.settle_report(&mut pending);
        if settled.is_err() {
            self.pending_reports.push_front(pending);
        }
        settled.map(Some)
    }

    /// Drop the report if its sequence number is already consumed or a cap permits dropping it.
    fn drop_report(
        &mut self,
        pending: &PendingWorkerReport<Item>,
    ) -> Result<Option<SettledReport>, RuntimeError> {
        let capped = is_capped_droppable_report(self.persisted.view(), &pending.report);
        let held = pending.seq.map_or(HeldReport::Unsequenced { recorded: false }, |seq| {
            sequenced_report(&self.persisted, &self.persisted_report_metadata, &pending.report, seq)
        });
        let Some(settled_report) = drop_report_disposition(pending.report.job_id(), held, capped)
        else {
            return Ok(None);
        };
        let settled = self.persisted.settle_without_event(&pending.report, pending.seq)?;
        self.acknowledge_pending_report(pending, settled);
        self.watch_forgotten(pending);
        Ok(Some(settled_report))
    }

    fn watch_job(&mut self, job: JobId) {
        record_watched_job(
            &mut self.recovered_jobs,
            &mut self.owned_jobs,
            job,
            self.worker.job_ownership(job).is_owned(),
        );
    }

    /// Preserve orphan job watches whenever a worker forgets a held or displaced report
    /// (via drop or refusal) that may have been the only reason the worker appeared to own it.
    fn watch_forgotten(&mut self, forgotten: &PendingWorkerReport<Item>) {
        if forgotten.reconcile_ownership {
            self.watch_job(forgotten.report.job_id());
        }
    }

    fn settle_report(
        &mut self,
        pending: &mut PendingWorkerReport<Item>,
    ) -> Result<SettledReport, RuntimeError> {
        if let Some(dropped) = self.drop_report(pending)? {
            return Ok(dropped);
        }
        self.ensure_event_log_capacity()?;
        let (command, resolved_pattern) = translate_worker_report(
            &self.persisted,
            &self.catalog,
            &mut self.contexts,
            &mut self.context_sink,
            &pending.report,
        )?;
        pending.event_id = pending.event_id.or_else(|| self.spare_report_event_id.take());
        let event_id = pending.ensure_event_id(&mut self.env)?;
        if let RefusalRoom::Full(limit) = self.refusal_room(pending.report.job_id())
            && let Some(reason) = self.persisted.refusal(event_id, &command, &self.contexts)
        {
            return self.drop_refused(pending, limit, reason).map(SettledReport::Processed);
        }
        self.admit_pending_worker_command(pending, event_id, command, resolved_pattern)
            .map(SettledReport::Processed)
    }

    fn refusal_room(&self, job: JobId) -> RefusalRoom {
        coordinator_refusal_room(&self.stored_refusals, self.persisted.view(), job)
    }

    /// Settle a refused report without persisting a refusal when refusal storage is full.
    fn drop_refused(
        &mut self,
        pending: &mut PendingWorkerReport<Item>,
        limit: RefusalLimit,
        reason: ReportRefusalReason,
    ) -> Result<TickOutcome, RuntimeError> {
        let settled = self.persisted.settle_without_event(&pending.report, pending.seq)?;
        self.spare_report_event_id = pending.event_id.take();
        self.acknowledge_pending_report(pending, settled);
        self.watch_forgotten(pending);
        Ok(TickOutcome::ReportDropped {
            job: pending.report.job_id(),
            cause: ReportDropCause::RefusalNotStored { limit, reason },
        })
    }

    fn admit_pending_worker_command(
        &mut self,
        pending: &mut PendingWorkerReport<Item>,
        event_id: EventId,
        command: Command,
        resolved_pattern: Option<(PatternId, PatternVersion)>,
    ) -> Result<TickOutcome, RuntimeError> {
        let report_job = pending.report.job_id();
        let result =
            match self.admit_worker_command_with_id(pending, event_id, command, resolved_pattern) {
                Err((RuntimeError::Store(err), PersistErrorOrigin::AcceptedJobSucceeded))
                    if err.is_permanent_record_error() =>
                {
                    self.admit_worker_command_with_id(
                        pending,
                        event_id,
                        Command::ReportFailure {
                            job: report_job,
                            reason: FailureKind::ValidationRejected,
                        },
                        None,
                    )
                    .map_err(|(fallback_err, _)| fallback_err)
                }
                Err((_, PersistErrorOrigin::RefusalWithoutRoom(reason))) => {
                    self.drop_refused(pending, RefusalLimit::Log, reason)
                }
                Err((err, _)) => Err(err),
                Ok(outcome) => Ok(outcome),
            };
        if matches!(&result, Err(RuntimeError::Store(StoreError::DuplicateEvent(dup))) if *dup == event_id)
        {
            pending.event_id = None;
        }
        result
    }

    fn acknowledge_pending_report(
        &mut self,
        completed: &PendingWorkerReport<Item>,
        settled: Settled,
    ) {
        let holds_another =
            self.worker.unacknowledged_report().map(normalize_worker_report).is_some_and(
                |unacked| {
                    unacked != completed.report
                        || self.worker.unacknowledged_report_seq() != completed.seq
                },
            );
        if !holds_another {
            acknowledge(&mut self.worker, &completed.report, settled);
        }
        let Some((job, next)) = next_cursor_for(&completed.report, completed.seq) else { return };
        // If the worker still holds another report with a reused number waiting in the queue,
        // wait until that report is settled before advancing its cursor so the drop is reported.
        let reused =
            job_with_reused_number(&self.persisted, &self.persisted_report_metadata, &self.worker);
        if reused != Some(job) {
            let stored = self.persisted.store().job_report_cursor(job);
            self.worker.restore_job_report_cursor(job, merge_worker_cursor(stored, next));
        }
    }

    fn admit_worker_command_with_id(
        &mut self,
        pending: &PendingWorkerReport<Item>,
        event_id: EventId,
        command: Command,
        resolved_pattern: Option<(PatternId, PatternVersion)>,
    ) -> Result<TickOutcome, (RuntimeError, PersistErrorOrigin)> {
        let metadata =
            build_accepted_report_metadata(&pending.report, pending.seq, resolved_pattern);
        let proposal =
            Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
        let room = self.refusal_room(pending.report.job_id());
        self.persisted
            .apply_and_persist_with_origin(proposal, &self.contexts, Some(&metadata), room)
            .and_then(|outcome| match outcome {
                PersistedOutcome::Accepted(accepted, settled) => {
                    match accepted.payload() {
                        Fact::CancelAcknowledged { job, .. } | Fact::JobRunning { job, .. } => {
                            if matches!(accepted.payload(), Fact::CancelAcknowledged { .. }) {
                                record_cancel_terminal_deadline(
                                    &mut self.cancel_terminal_deadlines,
                                    *job,
                                    self.worker.current_epoch_millis(),
                                );
                            }
                            if pending.reconcile_ownership {
                                let _ = self.recovered_jobs.insert(*job);
                            }
                            if self.worker.job_ownership(*job).is_owned() {
                                let _ = self.owned_jobs.insert(*job);
                            }
                        }
                        Fact::JobSucceeded { job, .. }
                        | Fact::JobFailed { job, .. }
                        | Fact::JobCancelled { job, .. } => {
                            let _ = self.cancel_terminal_deadlines.remove(job);
                            let _ = self.owned_jobs.remove(job);
                        }
                        _ => {}
                    }
                    drop(self.persisted_report_metadata.insert(accepted.id(), metadata));
                    drop(self.persisted_reports.insert(accepted.id(), pending.report.clone()));
                    self.acknowledge_pending_report(pending, settled);
                    if pending.worker_mutated
                        && let Fact::JobSucceeded { job, .. }
                        | Fact::JobFailed { job, .. }
                        | Fact::JobCancelled { job, .. } = accepted.payload()
                    {
                        fence_worker_job(self.persisted.view(), &mut self.worker, *job);
                    }
                    Ok(TickOutcome::Progressed(accepted))
                }
                PersistedOutcome::CapacityExceeded => {
                    Err((RuntimeError::EventLogCapacityExceeded, PersistErrorOrigin::Other))
                }
                PersistedOutcome::Refused { id, reason, settled } => {
                    record_stored_refusal(
                        &mut self.stored_refusals,
                        pending.report.job_id(),
                        &reason,
                    );
                    self.acknowledge_pending_report(pending, settled);
                    self.watch_forgotten(pending);
                    Ok(TickOutcome::ReportRefused { id, reason })
                }
            })
    }

    pub(super) fn apply_coordinator_command_with_id(
        &mut self,
        event_id: EventId,
        command: Command,
    ) -> Result<Accepted<Fact>, (RuntimeError, PersistErrorOrigin)> {
        let proposal =
            Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
        self.persisted
            .apply_and_persist_with_origin(proposal, &self.contexts, None, RefusalRoom::Free)
            .and_then(|outcome| match outcome {
                PersistedOutcome::Accepted(accepted, _) => Ok(accepted),
                PersistedOutcome::CapacityExceeded => {
                    Err((RuntimeError::EventLogCapacityExceeded, PersistErrorOrigin::Other))
                }
                PersistedOutcome::Refused { id, reason, .. } => Err((
                    RuntimeError::Refused { id, refusal: reason.into_refusal() },
                    PersistErrorOrigin::Other,
                )),
            })
    }

    pub(super) fn composite_rejection_reason_for_store_error(
        err: &StoreError,
    ) -> Option<CompositeEntryRejectionReason> {
        match err {
            StoreError::RecordTooLarge { .. } => {
                Some(CompositeEntryRejectionReason::RecordTooLarge)
            }
            StoreError::InvalidRecord(_) => Some(CompositeEntryRejectionReason::InvalidRecord),
            StoreError::DuplicateEvent(_)
            | StoreError::UnsupportedFormatVersion(_)
            | StoreError::CapacityExceeded { .. }
            | StoreError::UnsupportedOperation(_)
            | StoreError::CausalViolation(_)
            | StoreError::ContextIntegrity(_)
            | StoreError::CorruptLog { .. }
            | StoreError::InvalidPath(_)
            | StoreError::Poisoned(_)
            | StoreError::IdentityLost(_)
            | StoreError::RollbackFailed { .. }
            | StoreError::LockHeld
            | StoreError::Io { .. } => None,
        }
    }

    pub(super) fn enter_ready_composite(
        &mut self,
        ready: ReadyTransition,
    ) -> Result<TickOutcome, RuntimeError> {
        self.ensure_event_log_capacity()?;
        match self.persisted.view().derive_composite_entry_input(&ready, &self.contexts) {
            Ok(entry) => match self.intern_and_persist_context(entry.context) {
                Ok(entry_context_id) => {
                    let child_scope = self.env.next_scope_id().map_err(RuntimeError::Env)?;
                    let event_id =
                        self.env.next_event_id(COORDINATOR_PRODUCER).map_err(RuntimeError::Env)?;
                    let enter_cmd = Command::EnterComposite {
                        parent_scope: ready.scope,
                        child_scope,
                        transition: ready.transition,
                        selected_indices: ready.selected_indices.clone(),
                        entry_context_id,
                    };
                    match self.apply_coordinator_command_with_id(event_id, enter_cmd) {
                        Ok(accepted) => Ok(TickOutcome::Progressed(accepted)),
                        Err((
                            RuntimeError::Store(err),
                            PersistErrorOrigin::AcceptedCompositeEntered,
                        )) => match Self::composite_rejection_reason_for_store_error(&err) {
                            Some(reason) => self
                                .apply_coordinator_command_with_id(
                                    event_id,
                                    Command::RejectCompositeEntry {
                                        parent_scope: ready.scope,
                                        transition: ready.transition,
                                        selected_indices: ready.selected_indices,
                                        reason,
                                    },
                                )
                                .map(TickOutcome::Progressed)
                                .map_err(|(fallback_err, _)| fallback_err),
                            None => Err(RuntimeError::Store(err)),
                        },
                        Err((err, _)) => Err(err),
                    }
                }
                Err(RuntimeError::Store(err)) => {
                    match Self::composite_rejection_reason_for_store_error(&err) {
                        Some(reason) => self
                            .apply_coordinator_command(Command::RejectCompositeEntry {
                                parent_scope: ready.scope,
                                transition: ready.transition,
                                selected_indices: ready.selected_indices,
                                reason,
                            })
                            .map(TickOutcome::Progressed),
                        None => Err(RuntimeError::Store(err)),
                    }
                }
                Err(err) => Err(err),
            },
            Err(KernelError::Context(ContextError::LimitExceeded)) => self
                .apply_coordinator_command(Command::RejectCompositeEntry {
                    parent_scope: ready.scope,
                    transition: ready.transition,
                    selected_indices: ready.selected_indices,
                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                })
                .map(TickOutcome::Progressed),
            Err(KernelError::Context(ContextError::ByteLimitExceeded)) => self
                .apply_coordinator_command(Command::RejectCompositeEntry {
                    parent_scope: ready.scope,
                    transition: ready.transition,
                    selected_indices: ready.selected_indices,
                    reason: CompositeEntryRejectionReason::RecordTooLarge,
                })
                .map(TickOutcome::Progressed),
            Err(err) => Err(RuntimeError::Kernel(err)),
        }
    }

    pub(super) fn has_ready_structural_work(&self) -> bool {
        let view = self.persisted.view();
        !view.pending_expansions().is_empty()
            || !view.ready_composite_exits().is_empty()
            || !view.ready_composite_entries().is_empty()
            || !view.ready_atomic_transitions().is_empty()
    }

    fn materialize_diagnosed_tick(
        view: ExecutionView<'_>,
        diagnosed: DiagnosedTickOutcome<Vec<UnmatchedDataToken>>,
    ) -> TickOutcome {
        match diagnosed {
            DiagnosedTickOutcome::Completed => TickOutcome::Completed(view.root_exit_tokens()),
            DiagnosedTickOutcome::Blocked(counts) => TickOutcome::Blocked(counts),
            DiagnosedTickOutcome::Stuck(tokens) => TickOutcome::Stuck(tokens),
            DiagnosedTickOutcome::Idle => TickOutcome::Idle,
        }
    }

    fn diagnose_without_mutation(&self) -> TickOutcome {
        let view = self.persisted.view();
        let input = match plan_diagnosis(&view, &self.policy) {
            DiagnosisDisposition::Selected(counts) => TickDiagnosisInput::Selected(counts),
            DiagnosisDisposition::Blocked(counts) => TickDiagnosisInput::Blocked(counts),
            DiagnosisDisposition::Stuck(tokens) => TickDiagnosisInput::Stuck(tokens.into_vec()),
            DiagnosisDisposition::Waiting => TickDiagnosisInput::Waiting {
                root_exited: view.is_root_exited(),
                scopes_drained: view.is_all_scopes_drained(),
            },
        };
        Self::materialize_diagnosed_tick(view, diagnose_tick_outcome(input))
    }

    pub(super) fn schedule_or_diagnose(&mut self) -> Result<TickOutcome, RuntimeError> {
        let view = self.persisted.view();
        let input = match plan_submissions(&view, &self.policy) {
            SessionDisposition::Selected(batch) => {
                return self.submit_and_dispatch(batch.first());
            }
            SessionDisposition::Blocked(counts) => TickDiagnosisInput::Blocked(counts),
            SessionDisposition::Stuck(tokens) => TickDiagnosisInput::Stuck(tokens.into_vec()),
            SessionDisposition::Waiting => TickDiagnosisInput::Waiting {
                root_exited: view.is_root_exited(),
                scopes_drained: view.is_all_scopes_drained(),
            },
        };
        Ok(Self::materialize_diagnosed_tick(view, diagnose_tick_outcome(input)))
    }

    pub(super) fn submit_and_dispatch(
        &mut self,
        job_id: JobId,
    ) -> Result<TickOutcome, RuntimeError> {
        let (session_id, scope, transition) = self
            .persisted
            .view()
            .job(job_id)
            .map(|rec| (rec.session_id, rec.scope, rec.transition))
            .ok_or(RuntimeError::Kernel(KernelError::UnknownJob(job_id)))?;

        let input = match self.persisted.derive_effective_input(job_id, &self.contexts) {
            Ok(input) => input,
            Err(KernelError::Context(
                ContextError::LimitExceeded | ContextError::ByteLimitExceeded,
            )) => {
                return self
                    .apply_coordinator_command(Command::ReportFailure {
                        job: job_id,
                        reason: FailureKind::ValidationRejected,
                    })
                    .map(TickOutcome::Progressed);
            }
            Err(err) => return Err(RuntimeError::Kernel(err)),
        };

        let deadline_epoch_ms = self.worker.next_job_deadline(crate::JobDeadlineTarget {
            scope,
            transition,
            capability: *input.capability(),
        });
        let dispatched = DispatchedJob { job_id, scope, transition, input, deadline_epoch_ms };
        let view = self.persisted.view();
        let session_guidance = view.session_pending_guidance(session_id);
        let guidance_to_deliver = if session_guidance.is_empty() {
            view.pending_guidance().to_vec()
        } else {
            session_guidance.to_vec()
        };
        let provenance = self.worker.steered_producer_provenance(&dispatched, &guidance_to_deliver);
        let producer_descriptor_id = match provenance {
            crate::producer::ProducerProvenance::Recorded(recorded) => {
                Some(recorded.store_in(&mut self.artifacts).map_err(RuntimeError::Artifact)?)
            }
            crate::producer::ProducerProvenance::Synthetic => None,
        };
        let accepted = self.apply_coordinator_command(Command::SubmitJob {
            job: job_id,
            deadline_epoch_ms,
            producer_descriptor_id,
        })?;
        match self.worker.dispatch_with_guidance(dispatched, &guidance_to_deliver) {
            Ok(()) => {
                if self.worker.job_ownership(job_id).is_owned() {
                    let _ = self.owned_jobs.insert(job_id);
                }
                Ok(TickOutcome::Progressed(accepted))
            }
            Err(worker_err) => {
                self.pending_dispatch_failure = Some(job_id);
                Err(RuntimeError::Worker(worker_err))
            }
        }
    }
}
