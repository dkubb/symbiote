//! Direct coordinator lifecycle, steering, cancellation, and recovery-resolution commands.

use core::hash::Hash;

use symbiote_context::{Context, ContextId, ContextItemBytes};
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, Fact, FailureKind, JobId, RetrySafetyEvidence, SessionId,
    SteeringGuidance,
};
#[cfg(doc)]
use symbiote_kernel::{JobPhase, MAX_PENDING_STEERING_GUIDANCE};
use symbiote_petri::{GuardTag, WorkflowNet};

#[cfg(doc)]
use super::SteeringError;
use super::digest::{derive_session_identity, verify_or_bind_worker};
use super::errors::{check_inject_guidance_capacity, check_inject_session_guidance_capacity};
use super::ownership_witness::UnownedJobWitness;
use super::persisted::PersistedOutcome;
use super::{COORDINATOR_PRODUCER, Coordinator, RuntimeError};
#[cfg(doc)]
use crate::domain::SessionBinding;
use crate::domain::SessionRunSalt;
use crate::env::RuntimeEnv;
use crate::event_store::{ContextStoreSink, EventLogStore};
#[cfg(doc)]
use crate::worker::WorkerReport;
use crate::worker::{CancelSignal, WorkerPort};

impl<Item, S, P, W, E, R, C, A> Coordinator<Item, S, P, W, E, R, C, A>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    E: RuntimeEnv,
{
    pub(super) fn intern_and_persist_context(
        &mut self,
        context: Context<Item>,
    ) -> Result<ContextId, RuntimeError>
    where
        C: ContextStoreSink<Item>,
    {
        self.contexts
            .intern_with_persist(context, |id, ctx| self.context_sink.persist_context(id, ctx))
            .map_err(RuntimeError::Store)
            .and_then(|res| res.map_err(RuntimeError::Context))
            .and_then(|id| {
                self.contexts
                    .get(id)
                    .map_or(Ok(()), |stored| {
                        self.context_sink.ensure_persisted(id, stored).map_err(RuntimeError::Store)
                    })
                    .map(|()| id)
            })
    }

    pub(super) fn verify_or_bind_current_worker(&mut self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let was_unbound = self.worker.session_binding().is_none();
        let expected = self
            .session_binding
            .zip(self.session_initial_context_id.and_then(|id| self.contexts.get(id)));
        verify_or_bind_worker(&mut self.worker, expected)?;
        self.worker_sync = self.worker_sync.worker_bound(self.worker_was_bound, was_unbound);
        if self.worker.session_binding().is_some() {
            self.worker_was_bound = true;
        }
        Ok(())
    }

    /// Start a new `Session`, interning `initial_context`, persisting [`Fact::SessionStarted`],
    /// and binding [`WorkerPort`] to the resulting durable [`SessionBinding`].
    ///
    /// Additional `Session`s may be started on the same shared root `WorkflowNet` with distinct
    /// `SessionId`s and distinct initial `Context`s.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// already bound to another `Session`, or context interning, ID allocation, kernel
    /// admission, or persistence fails.
    pub fn start_session(
        &mut self,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        initial_context: Context<Item>,
        entry_outcome: GuardTag,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        let salt = if self.persisted.view().session_id().is_none() { self.run_salt } else { None };
        self.start_session_with_salt(session, workflow, initial_context, entry_outcome, salt)
    }

    /// Start a new `Session` with an explicit optional [`SessionRunSalt`], interning
    /// `initial_context` and persisting [`Fact::SessionStarted`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] under the same conditions as [`Self::start_session`].
    pub fn start_session_with_salt(
        &mut self,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        initial_context: Context<Item>,
        entry_outcome: GuardTag,
        run_salt: Option<SessionRunSalt>,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        self.prepare_direct_command()
            .and_then(|()| self.persisted.ensure_empty_store_for_fresh_start())
            .and_then(|()| self.intern_and_persist_context(initial_context))
            .and_then(|initial_context_id| {
                self.apply_coordinator_command(Command::StartSession {
                    session,
                    workflow,
                    initial_context_id,
                    entry_outcome,
                    run_salt,
                })
            })
            .and_then(|accepted| {
                if self.session_binding.is_none() {
                    let identity = derive_session_identity(self.persisted.view(), &self.contexts);
                    self.session_binding = identity.map(|(binding, _, _)| binding);
                    self.session_initial_context_id = identity.map(|(_, ctx_id, _)| ctx_id);
                }
                self.verify_or_bind_current_worker().map(|()| accepted)
            })
    }

    /// Complete an `Active` `Session` after its root `exit` `Token` arrives and all its work drains,
    /// persisting [`Fact::SessionCompleted`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown, not `Active`, or not ready to
    /// complete, or persistence fails.
    pub fn complete_session(&mut self, session: SessionId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::CompleteSession { session })
    }

    /// Cancel an `Active` `Session` without disturbing sibling `Session`s, persisting
    /// [`Fact::SessionCancelled`]. Subsequent [`Self::tick`] calls automatically cancel
    /// any remaining `Created` or uncancelled in-flight `Job`s of `session`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown or already terminal, or persistence fails.
    pub fn cancel_session(&mut self, session: SessionId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::CancelSession { session })
    }

    /// Advance an `Active` `Session`'s mutable head `ContextId` monotonically, interning and
    /// persisting `context` before admitting [`Fact::ContextUpdated`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown or not `Active`, `context` does
    /// not extend the current head or aliases another `Session`'s `ContextId`, or persistence fails.
    pub fn update_session_context(
        &mut self,
        session: SessionId,
        context: Context<Item>,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        self.prepare_direct_command()
            .and_then(|()| self.intern_and_persist_context(context))
            .and_then(|context_id| {
                self.apply_coordinator_command(Command::UpdateSessionContext {
                    session,
                    context_id,
                })
            })
    }

    /// Pause new `Job` admissions for one specific `Session` without blocking sibling `Session`s,
    /// persisting [`Fact::AdmissionsPaused`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown, not `Active`, or already `Paused`,
    /// or persistence fails.
    pub fn pause_session_admissions(
        &mut self,
        session: SessionId,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::PauseSessionAdmissions { session })
    }

    /// Resume new `Job` admissions for one specific `Session` after [`Self::pause_session_admissions`],
    /// persisting [`Fact::AdmissionsResumed`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown, not `Active`, or already `Running`,
    /// or persistence fails.
    pub fn resume_session_admissions(
        &mut self,
        session: SessionId,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::ResumeSessionAdmissions { session })
    }

    /// Append bounded operator [`SteeringGuidance`] durably to one specific `Session`'s FIFO
    /// queue by persisting [`Fact::SteeringGuidanceQueued`] with `session: Some(session)`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Steering`] wrapping [`SteeringError::QueueFull`] when
    /// [`MAX_PENDING_STEERING_GUIDANCE`] guidance entries are already buffered for `session`,
    /// or another [`RuntimeError`] if direct command preconditions or kernel validation fail.
    pub fn inject_session_guidance(
        &mut self,
        session: SessionId,
        guidance: SteeringGuidance,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()
            .and_then(|()| check_inject_session_guidance_capacity(self.persisted.view(), session))
            .and_then(|()| {
                self.apply_coordinator_command(Command::QueueSessionSteeringGuidance {
                    session,
                    guidance,
                })
            })
    }

    /// Issue a cooperative cancellation signal on `job`, persisting [`Fact::CancelRequested`]
    /// before notifying [`WorkerPort::send_cancel`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, or ID allocation, kernel admission, or persistence fails.
    pub fn request_cancel(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::RequestCancel { job }).inspect(|accepted| {
            self.worker.send_cancel(job, CancelSignal::Requested(accepted.id()));
        })
    }

    /// Pause new `Job` admissions durably by persisting [`Fact::AdmissionsPaused`],
    /// allowing in-flight `Job` reports and structural transitions to continue draining.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, the `Session` has not started or is already `Paused`,
    /// or ID allocation, kernel admission, or persistence fails.
    pub fn pause_admissions(&mut self) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::PauseAdmissions)
    }

    /// Resume new `Job` admissions durably by persisting [`Fact::AdmissionsResumed`]
    /// after a prior [`Self::pause_admissions`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, the `Session` has not started or is already `Running`,
    /// or ID allocation, kernel admission, or persistence fails.
    pub fn resume_admissions(&mut self) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::ResumeAdmissions)
    }

    /// Append bounded operator [`SteeringGuidance`] durably by persisting
    /// [`Fact::SteeringGuidanceQueued`] for FIFO delivery to the next submitted `Job`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Steering`] wrapping [`SteeringError::QueueFull`] when
    /// [`MAX_PENDING_STEERING_GUIDANCE`] guidance entries are already buffered, or
    /// another [`RuntimeError`] if a pending dispatch failure or worker report awaits
    /// flushing, `worker` is bound to another `Session`, the `Session` has not started,
    /// or ID allocation, kernel admission, or persistence fails.
    pub fn inject_guidance(
        &mut self,
        guidance: SteeringGuidance,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()?;
        check_inject_guidance_capacity(self.persisted.view())?;
        self.apply_coordinator_command(Command::QueueSteeringGuidance { guidance })
    }

    fn prepare_direct_command(&mut self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.verify_or_bind_current_worker()?;
        self.ensure_direct_command_ready()?;
        Ok(())
    }

    fn apply_direct_coordinator_command(
        &mut self,
        command: Command,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()?;
        self.apply_coordinator_command(command)
    }

    pub(super) fn probe_unowned_job(
        &mut self,
        job: JobId,
    ) -> Result<UnownedJobWitness, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()?;
        UnownedJobWitness::probe(job, self.worker.job_ownership(job))
    }

    /// Mark an unowned `Submitted` or `Running` `Job` as `InDoubt`, persisting [`Fact::JobInDoubt`].
    ///
    /// Enables a recovered [`Coordinator`] whose process crashed while a `Job` was
    /// `Submitted` or `Running` to move any unowned `Job` into `InDoubt` for
    /// standard reconciliation or [`Self::retry_job`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `job`, or ID allocation, kernel admission,
    /// or persistence fails.
    pub fn mark_in_doubt(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness = self.probe_unowned_job(job)?;
        let job = witness.into_job();
        let accepted = self.apply_coordinator_command(Command::MarkInDoubt { job })?;
        self.job_watches.loss_recorded(job);
        Ok(accepted)
    }

    /// Resolve an unowned `InDoubt` `Job` with an active cancellation signal into
    /// `JobPhase::Cancelled`, persisting [`Fact::JobCancelled`].
    ///
    /// Enables a recovered [`Coordinator`] that crashed between [`Fact::CancelRequested`]
    /// and [`Fact::CancelAcknowledged`] (and restarted with an unowning worker that moved
    /// `job` into `InDoubt`) to release admission capacity and terminate the cancelled `Job`
    /// without violating `CancelRequestedForbidsRetry`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `job`, `job` is unknown, not in
    /// [`JobPhase::InDoubt`], or has no active cancellation signal, or ID allocation,
    /// kernel admission, or persistence fails.
    pub fn resolve_in_doubt_cancelled(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness =
            self.probe_unowned_job(job)?.into_cancelled_in_doubt(self.persisted.view())?;
        let job = witness.into_job();
        let accepted = self.apply_coordinator_command(Command::ReportFailure {
            job,
            reason: FailureKind::Cancelled,
        })?;
        self.job_watches.ended(job);
        Ok(accepted)
    }

    /// Record typed [`RetrySafetyEvidence`] authorizing retry of an `InDoubt` `Job`,
    /// persisting [`Fact::RetryEvidenceRecorded`].
    ///
    /// Enables a [`Coordinator`] caller (such as a policy controller attesting an
    /// idempotent synthetic step) to record retry authorization directly before
    /// calling [`Self::retry_job`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `job`, or ID allocation, kernel admission,
    /// or persistence fails.
    pub fn record_retry_evidence(
        &mut self,
        job: JobId,
        evidence: RetrySafetyEvidence,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness = self.probe_unowned_job(job)?;
        self.apply_coordinator_command(Command::RecordRetryEvidence {
            job: witness.into_job(),
            evidence,
        })
    }

    /// Create a replacement for an unowned job. Cite its own [`Fact::JobFailed`] for a
    /// failed job or [`Fact::RetryEvidenceRecorded`] for a job in doubt.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `superseded`, or ID allocation, kernel
    /// admission, or persistence fails.
    pub fn retry_job(
        &mut self,
        superseded: JobId,
        evidence_event: EventId,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness = self.probe_unowned_job(superseded)?;
        let superseded = witness.into_job();
        let accepted =
            self.env.next_job_id().map_err(RuntimeError::Env).and_then(|replacement| {
                self.apply_coordinator_command(Command::RetryJob {
                    superseded,
                    replacement,
                    evidence_event,
                })
            })?;
        self.job_watches.ended(superseded);
        Ok(accepted)
    }

    fn ensure_direct_command_ready(&self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.ensure_no_pending_dispatch_failure()?;
        self.ensure_event_log_capacity()?;
        self.ensure_no_pending_report()?;
        Ok(())
    }

    const fn ensure_no_pending_dispatch_failure(&self) -> Result<(), RuntimeError> {
        if let Some(job) = self.pending_dispatch_failure {
            return Err(RuntimeError::PendingDispatchFailure(job));
        }
        Ok(())
    }

    pub(super) fn ensure_no_pending_report(&self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        if let Some(pending) = self.pending_reports.front() {
            return Err(RuntimeError::PendingWorkerReport(pending.report.job_id()));
        }
        if let Some(report) = self.worker.unacknowledged_report() {
            return Err(RuntimeError::PendingWorkerReport(report.job_id()));
        }
        Ok(())
    }

    pub(super) fn ensure_event_log_capacity(&self) -> Result<(), RuntimeError> {
        let log = self.persisted.view().event_log();
        if log.len() >= log.max_events().as_usize() {
            return Err(RuntimeError::EventLogCapacityExceeded);
        }
        Ok(())
    }

    pub(super) fn apply_coordinator_command(
        &mut self,
        command: Command,
    ) -> Result<Accepted<Fact>, RuntimeError> {
        self.ensure_event_log_capacity()?;
        self.env.next_event_id(COORDINATOR_PRODUCER).map_err(RuntimeError::Env).and_then(
            |event_id| {
                let proposal =
                    Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
                self.persisted.apply_and_persist(proposal, &self.contexts).and_then(|outcome| {
                    match outcome {
                        PersistedOutcome::Accepted(accepted, _) => Ok(accepted),
                        PersistedOutcome::CapacityExceeded => {
                            Err(RuntimeError::EventLogCapacityExceeded)
                        }
                        PersistedOutcome::Refused { id, reason, .. } => {
                            Err(RuntimeError::Refused { id, refusal: reason.into_refusal() })
                        }
                    }
                })
            },
        )
    }
}
