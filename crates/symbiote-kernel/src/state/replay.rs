//! Replay-time reconstruction of `Command` inputs from accepted `Fact` records.

use std::collections::BTreeSet;

use symbiote_context::ContextId;
use symbiote_event_log::EventId;
use symbiote_petri::{FireError, GuardTag, PortKind, TransitionId, WorkflowNet};

use super::ExecutionState;
use crate::domain::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, EpochMillis, FailureKind, JobId,
    JobPhase, KernelToken, RevisionId, ScopeInstanceId, SessionId, SessionRunSalt,
};
use crate::protocol::{Command, Fact, KernelError};

impl ExecutionState {
    fn job_running_command(&self, job: JobId) -> Result<Command, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        if job_state.record.phase() == JobPhase::InDoubt {
            Ok(Command::ReconcileRunning { job })
        } else {
            Ok(Command::MarkRunning { job })
        }
    }

    fn composite_entered_command(
        &self,
        event_id: EventId,
        parent_scope: ScopeInstanceId,
        child_scope: ScopeInstanceId,
        transition: TransitionId,
        consumed_tokens: &[KernelToken],
        entry_context_id: ContextId,
    ) -> Result<Command, KernelError> {
        let selected_indices =
            self.find_replay_indices(event_id, parent_scope, transition, consumed_tokens)?;
        Ok(Command::EnterComposite {
            parent_scope,
            child_scope,
            transition,
            selected_indices,
            entry_context_id,
        })
    }

    fn composite_entry_rejected_command(
        &self,
        event_id: EventId,
        parent_scope: ScopeInstanceId,
        transition: TransitionId,
        consumed_tokens: &[KernelToken],
        reason: CompositeEntryRejectionReason,
    ) -> Result<Command, KernelError> {
        let selected_indices =
            self.find_replay_indices(event_id, parent_scope, transition, consumed_tokens)?;
        Ok(Command::RejectCompositeEntry { parent_scope, transition, selected_indices, reason })
    }

    fn job_created_command(
        &self,
        event_id: EventId,
        scope: ScopeInstanceId,
        job: JobId,
        transition: TransitionId,
        input_tokens: &[(PortKind, KernelToken)],
    ) -> Result<Command, KernelError> {
        let expected: Vec<KernelToken> = input_tokens.iter().map(|(_, t)| *t).collect();
        let selected_indices = self.find_replay_indices(event_id, scope, transition, &expected)?;
        Ok(Command::CreateJob { scope, job, transition, selected_indices })
    }

    fn composite_exited_command(
        &self,
        event_id: EventId,
        child_scope: ScopeInstanceId,
        exit_token: KernelToken,
    ) -> Result<Command, KernelError> {
        let exit_token_index = self.find_replay_exit_index(event_id, child_scope, exit_token)?;
        Ok(Command::ExitComposite { child_scope, exit_token_index })
    }

    fn cancel_acknowledged_command(
        event_id: EventId,
        job: JobId,
        causes: &[EventId],
    ) -> Result<Command, KernelError> {
        let cancel_event =
            causes.first().copied().ok_or(KernelError::ReplayLogMismatch(event_id))?;
        Ok(Command::AcknowledgeCancel { job, cancel_event })
    }

    pub(super) fn command_from_fact(
        &self,
        event_id: EventId,
        fact: &Fact,
    ) -> Result<Command, KernelError> {
        match fact {
            Fact::SessionStarted {
                session: sid,
                workflow: wf,
                initial_context_id: ctx,
                entry_outcome: out,
                run_salt: salt,
                ..
            } => Ok(Self::start_session_command(*sid, wf, *ctx, *out, *salt)),
            Fact::JobCreated { scope: sc, job, transition: tr, input_tokens: inp, .. } => {
                self.job_created_command(event_id, *sc, *job, *tr, inp)
            }
            Fact::CompositeEntered {
                parent_scope: ps,
                child_scope: cs,
                transition: tr,
                consumed_tokens: toks,
                entry_context_id: ctx,
                ..
            } => self.composite_entered_command(event_id, *ps, *cs, *tr, toks, *ctx),
            Fact::CompositeEntryRejected {
                parent_scope: p,
                transition: t,
                consumed_tokens: k,
                reason: r,
                ..
            } => self.composite_entry_rejected_command(event_id, *p, *t, k, *r),
            Fact::CompositeExited { child_scope, exit_token, .. } => {
                self.composite_exited_command(event_id, *child_scope, *exit_token)
            }
            Fact::JobSubmitted {
                job: j, deadline_epoch_ms: d, producer_descriptor_id: p, ..
            } => Ok(Self::job_submitted_command(*j, *d, p.as_ref())),
            Fact::JobRunning { job, .. } => self.job_running_command(*job),
            Fact::JobInDoubt { job, .. } => Ok(Command::MarkInDoubt { job: *job }),
            Fact::RetryEvidenceRecorded { job, evidence, .. } => {
                Ok(Command::RecordRetryEvidence { job: *job, evidence: *evidence })
            }
            Fact::JobRetried { superseded: s, replacement: r, evidence_event: e, .. } => {
                Ok(Self::job_retried_command(*s, *r, *e))
            }
            Fact::CancelRequested { job, .. } => Ok(Command::RequestCancel { job: *job }),
            Fact::CancelAcknowledged { job, causes } => {
                Self::cancel_acknowledged_command(event_id, *job, causes)
            }
            Fact::JobSucceeded {
                job: j,
                outcome: o,
                output_context_id: c,
                proposed_expansion: e,
                ..
            } => Ok(Self::job_succeeded_command(*j, *o, *c, e.as_ref())),
            Fact::JobFailed { job, reason, .. } => {
                Ok(Command::ReportFailure { job: *job, reason: *reason })
            }
            Fact::JobCancelled { job, .. } => {
                Ok(Command::ReportFailure { job: *job, reason: FailureKind::Cancelled })
            }
            Fact::LateNotificationRecorded { job, detail, .. } => {
                Ok(Command::RecordLateNotification { job: *job, detail: detail.clone() })
            }
            Fact::SpliceAdmitted { scope: s, source_result_event: e, new_revision: r, .. } => {
                Ok(Self::splice_admitted_command(*s, *e, *r))
            }
            Fact::SpliceRejected { scope, source_result_event, .. } => Ok(Command::RejectSplice {
                scope: *scope,
                source_result_event: *source_result_event,
            }),
            Fact::AdmissionsPaused { session, .. } => Ok(session
                .map_or(Command::PauseAdmissions, |session| Command::PauseSessionAdmissions {
                    session,
                })),
            Fact::AdmissionsResumed { session, .. } => Ok(session
                .map_or(Command::ResumeAdmissions, |session| Command::ResumeSessionAdmissions {
                    session,
                })),
            Fact::SteeringGuidanceQueued { session, guidance, .. } => Ok(session.map_or_else(
                || Command::QueueSteeringGuidance { guidance: guidance.clone() },
                |session| Command::QueueSessionSteeringGuidance {
                    session,
                    guidance: guidance.clone(),
                },
            )),
            Fact::SessionCompleted { session, .. } => {
                Ok(Command::CompleteSession { session: *session })
            }
            Fact::SessionCancelled { session, .. } => {
                Ok(Command::CancelSession { session: *session })
            }
            Fact::ContextUpdated { session, context_id, .. } => {
                Ok(Command::UpdateSessionContext { session: *session, context_id: *context_id })
            }
        }
    }

    fn start_session_command(
        session: SessionId,
        workflow: &WorkflowNet<CapabilityId, GuardTag>,
        initial_context_id: ContextId,
        entry_outcome: GuardTag,
        run_salt: Option<SessionRunSalt>,
    ) -> Command {
        Command::StartSession {
            session,
            workflow: workflow.clone(),
            initial_context_id,
            entry_outcome,
            run_salt,
        }
    }

    fn job_submitted_command(
        job: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        producer_descriptor_id: Option<&ArtifactDigest>,
    ) -> Command {
        Command::SubmitJob {
            job,
            deadline_epoch_ms,
            producer_descriptor_id: producer_descriptor_id.cloned(),
        }
    }

    const fn job_retried_command(
        superseded: JobId,
        replacement: JobId,
        evidence_event: EventId,
    ) -> Command {
        Command::RetryJob { superseded, replacement, evidence_event }
    }

    fn job_succeeded_command(
        job: JobId,
        outcome: GuardTag,
        output_context_id: ContextId,
        proposed_expansion: Option<&WorkflowNet<CapabilityId, GuardTag>>,
    ) -> Command {
        Command::ReportSuccess {
            job,
            outcome,
            output_context_id,
            proposed_expansion: proposed_expansion.cloned(),
        }
    }

    const fn splice_admitted_command(
        scope: ScopeInstanceId,
        source_result_event: EventId,
        new_revision: RevisionId,
    ) -> Command {
        Command::AdmitSplice { scope, source_result_event, new_revision }
    }

    fn find_replay_indices(
        &self,
        event_id: EventId,
        scope: ScopeInstanceId,
        transition_id: TransitionId,
        expected_tokens: &[KernelToken],
    ) -> Result<Vec<usize>, KernelError> {
        let scope_state = self.scope(scope)?;
        let owner = scope_state.transition_owner(transition_id);
        let Some(transition) = scope_state.workflow_for(owner).net().transition(transition_id)
        else {
            return Err(KernelError::Petri(FireError::UnknownTransition(transition_id)));
        };
        if transition.inputs().len() != expected_tokens.len() {
            return Err(KernelError::ReplayLogMismatch(event_id));
        }
        let marking = scope_state.marking_for(owner);
        let mut used = BTreeSet::new();
        let mut indices = Vec::with_capacity(expected_tokens.len());
        for (port, expected) in transition.inputs().iter().zip(expected_tokens.iter()) {
            let place = port.place();
            let found = marking
                .tokens_at(place)
                .iter()
                .enumerate()
                .find(|&(idx, tok)| !used.contains(&(place, idx)) && tok == expected)
                .map(|(idx, _)| idx);
            let Some(idx) = found else {
                return Err(KernelError::ReplayLogMismatch(event_id));
            };
            let _ = used.insert((place, idx));
            indices.push(idx);
        }
        Ok(indices)
    }

    fn find_replay_exit_index(
        &self,
        event_id: EventId,
        child_scope: ScopeInstanceId,
        exit_token: KernelToken,
    ) -> Result<usize, KernelError> {
        let Some(child_state) = self.scopes.get(&child_scope) else {
            return Err(KernelError::UnknownScope(child_scope));
        };
        child_state
            .marking
            .tokens_at(child_state.active_workflow.exit())
            .iter()
            .position(|tok| *tok == exit_token)
            .ok_or(KernelError::ReplayLogMismatch(event_id))
    }
}
