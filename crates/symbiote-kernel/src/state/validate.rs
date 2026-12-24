//! Command validation rules minting move-once `WitnessedTransition` witnesses.

use symbiote_context::ContextId;
use symbiote_event_log::{CausalDepth, EventId};
use symbiote_petri::{GuardTag, PortKind, TransitionBody, TransitionId, WorkflowNet};

use super::context_join::{derive_composite_entry_outcome, token_dependencies};
use super::matching::{consume_enabled_inputs, dedup_causes};
use super::model::{
    AdmitSpliceEffect, CreateJobEffect, EnterCompositeEffect, ExitCompositeEffect,
    GuidanceConsumptionSource, ScopeState, ScopeWorkflowOwner, SessionState, SucceedJobEffect,
    TransitionEffect, UpdatePhaseEffect, ValidationMode,
};
use super::{ExecutionState, WitnessedTransition};
use crate::domain::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, CoordinatorSteeringState,
    EpochMillis, ExpansionState, FailureKind, JobId, JobLifecycle, JobPhase, KernelToken,
    MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_LATE_NOTIFICATIONS_PER_SESSION,
    MAX_PENDING_STEERING_GUIDANCE, MAX_RETRY_EVIDENCE_PER_JOB, RetrySafetyEvidence, RevisionId,
    ScopeInstanceId, ScopeOutputState, SessionId, SessionLateNotificationCount, SessionRunSalt,
    SessionStatus, SpliceAdmissibility, SpliceRejectionReason, SteeringGuidance,
};
use crate::proofs::{
    DependencySource, ExpansionAction, LifecycleAction, ScopeAction, ScopeRole, SessionAction,
    SteeringAction, check_context_ownership, check_expansion_resolution, check_phase_transition,
    check_retry_evidence_allowed, check_revision_strictly_increasing, check_same_session_tokens,
    check_scope_action, check_session_admission_allowed, check_session_late_notification_allowed,
    check_session_transition, check_steering_guidance_queue_allowed, check_steering_transition,
    dependency_source,
};
use crate::protocol::{Command, Fact, JobRecord, KernelError};

impl ExecutionState {
    /// Validate kernel domain preconditions for a [`Command`] into a move-once
    /// [`WitnessedTransition`] without mutating state or checking `EventLog`
    /// freshness or capacity.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] if any kernel domain precondition or invariant fails.
    pub(crate) fn validate_command(
        &self,
        event_id: EventId,
        command: Command,
    ) -> Result<WitnessedTransition, KernelError> {
        self.validate_command_with_mode(event_id, command, ValidationMode::Live)
    }

    pub(super) fn validate_command_with_mode(
        &self,
        event_id: EventId,
        command: Command,
        mode: ValidationMode,
    ) -> Result<WitnessedTransition, KernelError> {
        match command {
            Command::StartSession {
                session: sid,
                workflow: wf,
                initial_context_id: ctx,
                entry_outcome: out,
                run_salt: salt,
            } => self.validate_start_session(event_id, sid, wf, ctx, out, salt),
            _ if self.sessions.is_empty() => Err(KernelError::SessionNotStarted),
            Command::CreateJob { scope, job, transition, selected_indices } => {
                self.validate_create_job(event_id, scope, job, transition, &selected_indices)
            }
            Command::EnterComposite {
                parent_scope: ps,
                child_scope: cs,
                transition: tr,
                selected_indices: sel,
                entry_context_id: ctx,
            } => self.validate_enter_composite(event_id, ps, cs, tr, &sel, ctx),
            Command::RejectCompositeEntry {
                parent_scope: p,
                transition: t,
                selected_indices: i,
                reason: r,
            } => self.validate_reject_composite_entry(event_id, p, t, &i, r),
            Command::ExitComposite { child_scope, exit_token_index } => {
                self.validate_exit_composite(event_id, child_scope, exit_token_index)
            }
            Command::SubmitJob { job: j, deadline_epoch_ms: d, producer_descriptor_id: p } => {
                self.validate_submit_job(event_id, j, d, p)
            }
            Command::MarkRunning { job } => {
                self.validate_simple_phase(event_id, job, LifecycleAction::MarkRunning)
            }
            Command::MarkInDoubt { job } => {
                self.validate_simple_phase(event_id, job, LifecycleAction::MarkInDoubt(event_id))
            }
            Command::ReconcileRunning { job } => {
                self.validate_simple_phase(event_id, job, LifecycleAction::ReconcileRunning)
            }
            Command::RecordRetryEvidence { job, evidence } => {
                self.validate_record_retry_evidence(event_id, job, evidence, mode)
            }
            Command::RetryJob { superseded, replacement, evidence_event } => {
                self.validate_retry_job(event_id, superseded, replacement, evidence_event, mode)
            }
            Command::RequestCancel { job } => self.validate_request_cancel(event_id, job),
            Command::AcknowledgeCancel { job, cancel_event } => {
                self.validate_acknowledge_cancel(event_id, job, cancel_event)
            }
            Command::ReportSuccess {
                job: j,
                outcome: o,
                output_context_id: c,
                proposed_expansion: e,
            } => self.validate_report_success(event_id, j, o, c, e),
            Command::ReportFailure { job, reason } => {
                self.validate_report_failure(event_id, job, reason)
            }
            Command::RecordLateNotification { job, detail } => {
                self.validate_late_notification(event_id, job, detail, mode)
            }
            Command::AdmitSplice { scope, source_result_event, new_revision } => {
                self.validate_admit_splice(event_id, scope, source_result_event, new_revision)
            }
            Command::RejectSplice { scope, source_result_event } => {
                self.validate_reject_splice(event_id, scope, source_result_event)
            }
            Command::PauseAdmissions => {
                self.validate_steering_transition(event_id, None, SteeringAction::Pause)
            }
            Command::ResumeAdmissions => {
                self.validate_steering_transition(event_id, None, SteeringAction::Resume)
            }
            Command::QueueSteeringGuidance { guidance } => {
                self.validate_queue_steering_guidance(event_id, None, guidance)
            }
            Command::CompleteSession { session } => {
                self.validate_complete_session(event_id, session)
            }
            Command::CancelSession { session } => self.validate_cancel_session(event_id, session),
            Command::UpdateSessionContext { session, context_id } => {
                self.validate_update_session_context(event_id, session, context_id)
            }
            Command::PauseSessionAdmissions { session } => {
                self.validate_steering_transition(event_id, Some(session), SteeringAction::Pause)
            }
            Command::ResumeSessionAdmissions { session } => {
                self.validate_steering_transition(event_id, Some(session), SteeringAction::Resume)
            }
            Command::QueueSessionSteeringGuidance { session, guidance } => {
                self.validate_queue_steering_guidance(event_id, Some(session), guidance)
            }
        }
    }

    fn session(&self, session: SessionId) -> Result<&SessionState, KernelError> {
        self.sessions.get(&session).ok_or(KernelError::UnknownSession(session))
    }

    fn ensure_session_active(&self, session: SessionId) -> Result<&SessionState, KernelError> {
        let state = self.session(session)?;
        if !state.record.status.is_active() {
            return Err(KernelError::SessionNotActive { session, status: state.record.status });
        }
        Ok(state)
    }

    fn ensure_context_ownership(
        &self,
        context_id: ContextId,
        requester: SessionId,
    ) -> Result<(), KernelError> {
        if let Some(&owner) = self.context_to_session.get(&context_id)
            && !check_context_ownership(Some(owner), requester)
        {
            return Err(KernelError::ContextOwnedByAnotherSession { context_id, owner, requester });
        }
        Ok(())
    }

    fn resolve_tokens_session(
        &self,
        tokens: &[(PortKind, KernelToken)],
    ) -> Result<SessionId, KernelError> {
        let mut resolved: Option<SessionId> = None;
        for owner in tokens
            .iter()
            .filter_map(|&(_, token)| self.context_to_session.get(token.data()).copied())
        {
            match resolved {
                None => resolved = Some(owner),
                Some(expected) => {
                    if !check_same_session_tokens(expected, owner) {
                        return Err(KernelError::CrossSessionTokenMix { expected, actual: owner });
                    }
                }
            }
        }
        resolved.ok_or(KernelError::SessionNotStarted)
    }

    fn validate_start_session(
        &self,
        event_id: EventId,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        initial_context_id: ContextId,
        entry_outcome: GuardTag,
        run_salt: Option<SessionRunSalt>,
    ) -> Result<WitnessedTransition, KernelError> {
        if self.sessions.contains_key(&session) {
            return Err(KernelError::SessionAlreadyStarted);
        }
        self.ensure_context_ownership(initial_context_id, session)?;
        let causes = if let Some(root_wf) = &self.root_initial_workflow {
            if workflow != *root_wf {
                return Err(KernelError::SessionWorkflowMismatch { session });
            }
            self.root_start_event.into_iter().collect()
        } else {
            Vec::new()
        };
        let entry_token = KernelToken::new(event_id, initial_context_id, entry_outcome);
        let fact = Fact::SessionStarted {
            session,
            workflow: workflow.clone(),
            initial_context_id,
            entry_outcome,
            run_salt,
            causes,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::StartSession { session, workflow, entry_token, run_salt },
        })
    }

    fn validate_complete_session(
        &self,
        event_id: EventId,
        session: SessionId,
    ) -> Result<WitnessedTransition, KernelError> {
        let session_state = self.session(session)?;
        let ready = self.view().is_session_ready_to_complete(session);
        if check_session_transition(session_state.record.status, ready, SessionAction::Complete)
            .is_none()
        {
            if !session_state.record.status.is_active() {
                return Err(KernelError::InvalidSessionTransition {
                    session,
                    current: session_state.record.status,
                    target: SessionStatus::Completed,
                });
            }
            return Err(KernelError::SessionNotReadyToComplete(session));
        }
        let raw_causes: Vec<EventId> = session_state.all_session_events.iter().copied().collect();
        let causes = dedup_causes(&raw_causes);
        let fact =
            Fact::SessionCompleted { session, head_context_id: session_state.record.head, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::CompleteSession { session },
        })
    }

    fn validate_cancel_session(
        &self,
        event_id: EventId,
        session: SessionId,
    ) -> Result<WitnessedTransition, KernelError> {
        let session_state = self.session(session)?;
        if check_session_transition(session_state.record.status, false, SessionAction::Cancel)
            .is_none()
        {
            return Err(KernelError::InvalidSessionTransition {
                session,
                current: session_state.record.status,
                target: SessionStatus::Cancelled,
            });
        }
        let raw_causes: Vec<EventId> = session_state.active_gated_events.iter().copied().collect();
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::SessionCancelled { session, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::CancelSession { session },
        })
    }

    fn validate_update_session_context(
        &self,
        event_id: EventId,
        session: SessionId,
        context_id: ContextId,
    ) -> Result<WitnessedTransition, KernelError> {
        let session_state = self.ensure_session_active(session)?;
        self.ensure_context_ownership(context_id, session)?;
        let previous_head = session_state.record.head;
        let mut raw_causes = Vec::new();
        raw_causes.push(
            session_state.latest_context_update_event.unwrap_or(session_state.record.start_event),
        );
        raw_causes.extend(session_state.context_events_since_update.iter().copied());
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::ContextUpdated { session, previous_head, context_id, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdateSessionContext { session, previous_head, context_id },
        })
    }

    fn validate_create_job(
        &self,
        event_id: EventId,
        scope: ScopeInstanceId,
        job: JobId,
        transition_id: TransitionId,
        selected_indices: &[usize],
    ) -> Result<WitnessedTransition, KernelError> {
        let scope_state = self.scope(scope)?;
        if self.jobs.contains_key(&job) {
            return Err(KernelError::DuplicateJob(job));
        }
        let owner = scope_state.transition_owner(transition_id);
        let (transition, next_marking, input_tokens) = consume_enabled_inputs(
            scope_state.workflow_for(owner).net(),
            scope_state.marking_for(owner),
            transition_id,
            selected_indices,
        )?;
        let TransitionBody::Atomic(capability) = *transition.body() else {
            return Err(KernelError::ExpectedAtomicTransition(transition_id));
        };
        let session_id = self.resolve_tokens_session(&input_tokens)?;
        let _ = self.ensure_session_active(session_id)?;
        let mut raw_causes: Vec<EventId> =
            input_tokens.iter().map(|(_, token)| *token.origin()).collect();
        raw_causes.push(scope_state.latest_structural_event);
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::JobCreated {
            scope,
            revision: scope_state.active_revision,
            job,
            transition: transition_id,
            input_tokens: input_tokens.clone(),
            causes,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::CreateJob(CreateJobEffect {
                session_id,
                scope,
                owner,
                revision: scope_state.active_revision,
                job,
                transition: transition_id,
                capability,
                next_marking,
                input_tokens,
            }),
        })
    }

    fn validate_enter_composite(
        &self,
        event_id: EventId,
        parent_scope: ScopeInstanceId,
        child_scope: ScopeInstanceId,
        transition_id: TransitionId,
        selected_indices: &[usize],
        entry_context_id: ContextId,
    ) -> Result<WitnessedTransition, KernelError> {
        let parent_state = self.scope(parent_scope)?;
        if self.scopes.contains_key(&child_scope) {
            return Err(KernelError::ScopeAlreadyExists(child_scope));
        }
        let parent_continuation = parent_state.transition_owner(transition_id);
        let (transition, next_parent_marking, consumed_pairs) = consume_enabled_inputs(
            parent_state.workflow_for(parent_continuation).net(),
            parent_state.marking_for(parent_continuation),
            transition_id,
            selected_indices,
        )?;
        let TransitionBody::Composite(child_wf) = transition.body() else {
            return Err(KernelError::ExpectedCompositeTransition(transition_id));
        };
        let session_id = self.resolve_tokens_session(&consumed_pairs)?;
        let session_state = self.ensure_session_active(session_id)?;
        self.ensure_context_ownership(entry_context_id, session_id)?;
        if let DependencySource::One(expected) =
            dependency_source(&token_dependencies(&consumed_pairs))
            && entry_context_id != expected
        {
            return Err(KernelError::CompositeEntryContextMismatch {
                expected: Some(expected),
                supplied: entry_context_id,
            });
        }
        let entry_outcome = derive_composite_entry_outcome(&consumed_pairs);
        let consumed_tokens: Vec<KernelToken> =
            consumed_pairs.iter().map(|(_, token)| *token).collect();
        let mut raw_causes: Vec<EventId> =
            consumed_tokens.iter().map(|token| *token.origin()).collect();
        raw_causes.push(parent_state.latest_structural_event);
        raw_causes.extend(session_state.latest_context_update_event);
        let causes = dedup_causes(&raw_causes);
        let entry_token = KernelToken::new(event_id, entry_context_id, entry_outcome);
        let fact = Fact::CompositeEntered {
            parent_scope,
            child_scope,
            parent_revision: parent_state.active_revision,
            transition: transition_id,
            consumed_tokens,
            entry_context_id,
            entry_outcome,
            causes,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::EnterComposite(EnterCompositeEffect {
                session_id,
                parent_scope,
                parent_continuation,
                child_scope,
                transition: transition_id,
                next_parent_marking,
                child_workflow: (**child_wf).clone(),
                consumed_pairs,
                entry_token,
            }),
        })
    }

    fn validate_reject_composite_entry(
        &self,
        event_id: EventId,
        parent_scope: ScopeInstanceId,
        transition_id: TransitionId,
        selected_indices: &[usize],
        reason: CompositeEntryRejectionReason,
    ) -> Result<WitnessedTransition, KernelError> {
        let parent_state = self.scope(parent_scope)?;
        let role = if parent_state.parent.is_some() { ScopeRole::Child } else { ScopeRole::Root };
        let _ =
            check_scope_action(parent_state.output_state, role, ScopeAction::RejectCompositeEntry);
        let parent_continuation = parent_state.transition_owner(transition_id);
        let (transition, next_parent_marking, consumed_pairs) = consume_enabled_inputs(
            parent_state.workflow_for(parent_continuation).net(),
            parent_state.marking_for(parent_continuation),
            transition_id,
            selected_indices,
        )?;
        let TransitionBody::Composite(_) = transition.body() else {
            return Err(KernelError::ExpectedCompositeTransition(transition_id));
        };
        let session_id = self.resolve_tokens_session(&consumed_pairs)?;
        let _ = self.ensure_session_active(session_id)?;
        if reason == CompositeEntryRejectionReason::ContextLimitExceeded
            && dependency_source(&token_dependencies(&consumed_pairs)) != DependencySource::Several
        {
            return Err(KernelError::CompositeEntryStillAdmissible {
                scope: parent_scope,
                transition: transition_id,
            });
        }
        let consumed_tokens: Vec<KernelToken> =
            consumed_pairs.iter().map(|(_, token)| *token).collect();
        let mut raw_causes: Vec<EventId> =
            consumed_tokens.iter().map(|token| *token.origin()).collect();
        raw_causes.push(parent_state.latest_structural_event);
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::CompositeEntryRejected {
            parent_scope,
            parent_revision: parent_state.active_revision,
            transition: transition_id,
            consumed_tokens,
            reason,
            causes,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RejectCompositeEntry {
                session_id,
                parent_scope,
                parent_continuation,
                transition: transition_id,
                consumed_pairs,
                reason,
                next_parent_marking,
            },
        })
    }

    fn validate_exit_composite(
        &self,
        event_id: EventId,
        child_scope: ScopeInstanceId,
        exit_token_index: usize,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(child_state) = self.scopes.get(&child_scope) else {
            return Err(KernelError::UnknownScope(child_scope));
        };
        let Some(parent) = &child_state.parent else {
            let _ = check_scope_action(
                child_state.output_state,
                ScopeRole::Root,
                ScopeAction::ExitComposite,
            );
            return Err(KernelError::CannotExitRootScope);
        };
        let next_output_state = check_scope_action(
            child_state.output_state,
            ScopeRole::Child,
            ScopeAction::ExitComposite,
        )
        .unwrap_or(ScopeOutputState::Returned);
        let exit_place = child_state.active_workflow.exit();
        let exit_tokens = child_state.marking.tokens_at(exit_place);
        let Some(&exit_token) = exit_tokens.get(exit_token_index) else {
            return Err(KernelError::MissingExitToken {
                scope: child_scope,
                index: exit_token_index,
                available: exit_tokens.len(),
            });
        };
        let session_id = parent.session_id;
        let parent_outputs = self
            .scopes
            .get(&parent.parent_scope)
            .and_then(|ps| ps.declared_outputs.get(&parent.parent_transition))
            .cloned()
            .unwrap_or_default();
        let parent_output_token = KernelToken::new(event_id, *exit_token.data(), *exit_token.tag());
        let causes = dedup_causes(&[parent.enter_event, *exit_token.origin()]);
        let fact = Fact::CompositeExited {
            parent_scope: parent.parent_scope,
            child_scope,
            exit_token,
            causes,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::ExitComposite(ExitCompositeEffect {
                session_id,
                parent_scope: parent.parent_scope,
                parent_continuation: parent.parent_continuation,
                child_scope,
                parent_outputs,
                exit_place,
                exit_token_index,
                exit_token_origin: *exit_token.origin(),
                parent_output_token,
                next_output_state,
            }),
        })
    }

    fn validate_submit_job(
        &self,
        event_id: EventId,
        job: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        producer_descriptor_id: Option<ArtifactDigest>,
    ) -> Result<WitnessedTransition, KernelError> {
        if !self.steering_state.allows_admissions() {
            return Err(KernelError::AdmissionsPaused);
        }
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let session_id = job_state.record.session_id;
        let session_state = self.ensure_session_active(session_id)?;
        if !check_session_admission_allowed(
            self.steering_state,
            session_state.record.steering_state,
            session_state.record.status,
        ) {
            return Err(KernelError::AdmissionsPaused);
        }
        let Some(outcome) =
            check_phase_transition(job_state.record.lifecycle, false, LifecycleAction::Submit)
        else {
            return Err(KernelError::InvalidPhaseTransition {
                job,
                phase: job_state.record.phase(),
            });
        };
        let (consumed_guidance_count, guidance_source) =
            if let Some(count) = session_state.pending_guidance.consumed_count() {
                (Some(count), GuidanceConsumptionSource::Session(session_id))
            } else if let Some(count) = self.pending_guidance.consumed_count() {
                (Some(count), GuidanceConsumptionSource::Global)
            } else {
                (None, GuidanceConsumptionSource::None)
            };
        let mut raw_causes = vec![job_state.latest_event];
        raw_causes.extend(self.latest_steering_event);
        raw_causes.extend(session_state.latest_steering_event);
        raw_causes.extend(session_state.latest_guidance_event);
        if guidance_source != GuidanceConsumptionSource::Session(session_id) {
            raw_causes.extend(self.latest_guidance_event);
        }
        let causes = dedup_causes(&raw_causes);
        Ok(WitnessedTransition {
            event_id,
            fact: Fact::JobSubmitted {
                job,
                deadline_epoch_ms,
                producer_descriptor_id: producer_descriptor_id.clone(),
                consumed_guidance_count,
                causes,
            },
            effect: TransitionEffect::UpdatePhase(UpdatePhaseEffect {
                session_id,
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms,
                producer_descriptor_id,
                guidance_source,
            }),
        })
    }

    fn validate_simple_phase(
        &self,
        event_id: EventId,
        job: JobId,
        action: LifecycleAction,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let Some(outcome) = check_phase_transition(job_state.record.lifecycle, false, action)
        else {
            return Err(KernelError::InvalidPhaseTransition {
                job,
                phase: job_state.record.phase(),
            });
        };
        let causes = vec![job_state.latest_event];
        let fact = match action {
            LifecycleAction::MarkInDoubt(_) => Fact::JobInDoubt { job, causes },
            _ => Fact::JobRunning { job, causes },
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdatePhase(UpdatePhaseEffect {
                session_id: job_state.record.session_id,
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                guidance_source: GuidanceConsumptionSource::None,
            }),
        })
    }

    fn validate_record_retry_evidence(
        &self,
        event_id: EventId,
        job: JobId,
        evidence: RetrySafetyEvidence,
        mode: ValidationMode,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let JobLifecycle::InDoubt { in_doubt_event, cancel_request } = job_state.record.lifecycle
        else {
            return Err(KernelError::InvalidPhaseTransition {
                job,
                phase: job_state.record.phase(),
            });
        };
        if matches!(mode, ValidationMode::Live)
            && check_retry_evidence_allowed(
                job_state.record.lifecycle,
                job_state.doubt.evidence_count(),
            )
            .is_none()
        {
            if cancel_request.is_some() {
                return Err(KernelError::CancelRequestedForbidsRetry(job));
            }
            return Err(KernelError::RetryEvidenceLimitExceeded {
                job,
                max: MAX_RETRY_EVIDENCE_PER_JOB,
            });
        }
        let causes = dedup_causes(&[in_doubt_event, job_state.latest_event]);
        let fact = Fact::RetryEvidenceRecorded { job, evidence, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RecordRetryEvidence {
                session_id: job_state.record.session_id,
                job,
            },
        })
    }

    fn validate_retry_job(
        &self,
        event_id: EventId,
        superseded: JobId,
        replacement: JobId,
        evidence_event: EventId,
        mode: ValidationMode,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&superseded) else {
            return Err(KernelError::UnknownJob(superseded));
        };
        let session_id = job_state.record.session_id;
        let _ = self.ensure_session_active(session_id)?;
        if self.jobs.contains_key(&replacement) {
            return Err(KernelError::DuplicateJob(replacement));
        }
        let JobLifecycle::InDoubt { in_doubt_event, cancel_request } = job_state.record.lifecycle
        else {
            return Err(KernelError::InvalidPhaseTransition {
                job: superseded,
                phase: job_state.record.phase(),
            });
        };
        let has_evidence = match mode {
            ValidationMode::Live => job_state.doubt.has_evidence(evidence_event),
            // Logs persisted before evidence was scoped to its doubt may cite evidence from
            // an earlier doubt; replay accepts them so historical logs remain readable.
            ValidationMode::Replay => {
                self.view().retry_evidence(superseded, evidence_event).is_some()
            }
        };
        if check_phase_transition(job_state.record.lifecycle, has_evidence, LifecycleAction::Retry)
            .is_none()
        {
            if cancel_request.is_some() {
                return Err(KernelError::CancelRequestedForbidsRetry(superseded));
            }
            return Err(KernelError::RetryEvidenceNotFound { job: superseded, evidence_event });
        }
        let causes = dedup_causes(&[evidence_event, in_doubt_event, job_state.latest_event]);
        let fact = Fact::JobRetried { superseded, replacement, evidence_event, causes };
        let replacement_record = JobRecord {
            job_id: replacement,
            session_id,
            scope: job_state.record.scope,
            revision: job_state.record.revision,
            transition: job_state.record.transition,
            capability: job_state.record.capability,
            lifecycle: JobLifecycle::Created,
            input_tokens: job_state.record.input_tokens.clone(),
            causal_depth: CausalDepth::ZERO,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RetryJob { session_id, superseded, replacement_record },
        })
    }

    fn validate_request_cancel(
        &self,
        event_id: EventId,
        job: JobId,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let Some(outcome) = check_phase_transition(
            job_state.record.lifecycle,
            false,
            LifecycleAction::RequestCancel(event_id),
        ) else {
            return match job_state.record.lifecycle {
                JobLifecycle::Submitted { cancel_request: Some(_) }
                | JobLifecycle::Running { cancel_request: Some(_) } => {
                    Err(KernelError::CancelAlreadyRequested(job))
                }
                other => Err(KernelError::InvalidPhaseTransition { job, phase: other.phase() }),
            };
        };
        let fact = Fact::CancelRequested { job, causes: vec![job_state.latest_event] };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdatePhase(UpdatePhaseEffect {
                session_id: job_state.record.session_id,
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                guidance_source: GuidanceConsumptionSource::None,
            }),
        })
    }

    fn validate_acknowledge_cancel(
        &self,
        event_id: EventId,
        job: JobId,
        cancel_event: EventId,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let expected = match job_state.record.lifecycle {
            JobLifecycle::Running { cancel_request: Some(expected) } => expected,
            JobLifecycle::Running { cancel_request: None } => {
                return Err(KernelError::CancelNotRequested(job));
            }
            other => {
                return Err(KernelError::InvalidPhaseTransition { job, phase: other.phase() });
            }
        };
        let Some(outcome) = check_phase_transition(
            job_state.record.lifecycle,
            false,
            LifecycleAction::AcknowledgeCancel {
                cancel_event,
                ack_event: event_id,
                bounding_deadline: job_state.record.deadline_epoch_ms,
            },
        ) else {
            return Err(KernelError::CancelRequestMismatch {
                job,
                expected,
                supplied: cancel_event,
            });
        };
        let causes = dedup_causes(&[expected, job_state.latest_event]);
        let fact = Fact::CancelAcknowledged { job, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdatePhase(UpdatePhaseEffect {
                session_id: job_state.record.session_id,
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                guidance_source: GuidanceConsumptionSource::None,
            }),
        })
    }

    fn validate_report_success(
        &self,
        event_id: EventId,
        job: JobId,
        outcome: GuardTag,
        output_context_id: ContextId,
        proposed_expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        if matches!(job_state.record.lifecycle, JobLifecycle::CancelObserved { .. }) {
            return Err(KernelError::ObservedCancellationForbidsSuccess(job));
        }
        let Some(transition_outcome) =
            check_phase_transition(job_state.record.lifecycle, false, LifecycleAction::Succeed)
        else {
            return Err(KernelError::InvalidPhaseTransition {
                job,
                phase: job_state.record.phase(),
            });
        };
        let session_id = job_state.record.session_id;
        self.ensure_context_ownership(output_context_id, session_id)?;
        let (owner, output_places) = self.scopes.get(&job_state.record.scope).map_or(
            (ScopeWorkflowOwner::Active, Vec::new()),
            |s| {
                (
                    s.transition_owner(job_state.record.transition),
                    s.declared_outputs
                        .get(&job_state.record.transition)
                        .cloned()
                        .unwrap_or_default(),
                )
            },
        );
        let mut raw_causes = vec![job_state.latest_event];
        raw_causes
            .extend(self.sessions.get(&session_id).and_then(|s| s.latest_context_update_event));
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::JobSucceeded {
            job,
            outcome,
            output_context_id,
            proposed_expansion: proposed_expansion.clone(),
            causes,
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::SucceedJob(SucceedJobEffect {
                session_id,
                job,
                next_lifecycle: transition_outcome.next_lifecycle,
                scope: job_state.record.scope,
                owner,
                transition: job_state.record.transition,
                output_places,
                outcome,
                output_context_id,
                proposed_expansion,
            }),
        })
    }

    fn validate_report_failure(
        &self,
        event_id: EventId,
        job: JobId,
        reason: FailureKind,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        if matches!(job_state.record.lifecycle, JobLifecycle::CancelObserved { .. })
            && !matches!(reason, FailureKind::Cancelled | FailureKind::TimedOut)
        {
            return Err(KernelError::InvalidObservedCancelFailure { job, reason });
        }
        let Some(outcome) = check_phase_transition(
            job_state.record.lifecycle,
            false,
            LifecycleAction::Fail(reason),
        ) else {
            return Err(KernelError::InvalidPhaseTransition {
                job,
                phase: job_state.record.phase(),
            });
        };
        let fact = if outcome.next_phase() == JobPhase::Cancelled {
            let causes = if let Some(ack) = job_state.record.lifecycle.cancel_acknowledged_event() {
                vec![ack]
            } else if let Some(req) = job_state.record.cancel_requested_event() {
                dedup_causes(&[req, job_state.latest_event])
            } else {
                vec![job_state.latest_event]
            };
            Fact::JobCancelled { job, causes }
        } else {
            Fact::JobFailed { job, reason, causes: vec![job_state.latest_event] }
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdatePhase(UpdatePhaseEffect {
                session_id: job_state.record.session_id,
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                guidance_source: GuidanceConsumptionSource::None,
            }),
        })
    }

    fn validate_late_notification(
        &self,
        event_id: EventId,
        job: JobId,
        detail: String,
        mode: ValidationMode,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let session_id = job_state.record.session_id;
        let session_late_count = self
            .sessions
            .get(&session_id)
            .map_or(SessionLateNotificationCount::ZERO, |s| s.record.late_notification_count);
        let phase = job_state.record.phase();
        let (next_count, next_session_count) = match mode {
            ValidationMode::Live => {
                let Some(pair) = check_session_late_notification_allowed(
                    phase,
                    job_state.late_notification_count,
                    session_late_count,
                ) else {
                    if !matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
                    {
                        return Err(KernelError::LateNotificationRequiresTerminalPredecessor {
                            job,
                            phase,
                        });
                    }
                    if !job_state.late_notification_count.can_record() {
                        return Err(KernelError::LateNotificationLimitExceeded {
                            job,
                            max: MAX_LATE_NOTIFICATIONS_PER_JOB,
                        });
                    }
                    return Err(KernelError::SessionLateNotificationLimitExceeded {
                        max: MAX_LATE_NOTIFICATIONS_PER_SESSION,
                    });
                };
                pair
            }
            ValidationMode::Replay => {
                if !matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled) {
                    return Err(KernelError::LateNotificationRequiresTerminalPredecessor {
                        job,
                        phase,
                    });
                }
                let Some(next_count) = job_state.late_notification_count.increment() else {
                    return Err(KernelError::LateNotificationLimitExceeded {
                        job,
                        max: MAX_LATE_NOTIFICATIONS_PER_JOB,
                    });
                };
                let next_session_count =
                    session_late_count.increment().unwrap_or(SessionLateNotificationCount::MAX);
                (next_count, next_session_count)
            }
        };
        let fact =
            Fact::LateNotificationRecorded { job, detail, causes: vec![job_state.latest_event] };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RecordLateNotification {
                session_id,
                job,
                next_count,
                next_session_count,
            },
        })
    }

    fn validate_admit_splice(
        &self,
        event_id: EventId,
        scope: ScopeInstanceId,
        source_result_event: EventId,
        new_revision: RevisionId,
    ) -> Result<WitnessedTransition, KernelError> {
        let scope_state = self.scope(scope)?;
        let Some(pending) = self.pending_expansions.get(&source_result_event) else {
            return Err(KernelError::PendingExpansionNotFound { scope, source_result_event });
        };
        if pending.scope != scope {
            return Err(KernelError::PendingExpansionNotFound { scope, source_result_event });
        }
        if !check_revision_strictly_increasing(self.highest_revision, new_revision) {
            return Err(KernelError::RevisionNotStrictlyIncreasing {
                current: self.highest_revision,
                proposed: new_revision,
            });
        }
        let (admissibility, plan) =
            match scope_state.plan_splice(pending.transition, &pending.child_workflow) {
                Ok(plan) => (SpliceAdmissibility::Admissible, Ok(plan)),
                Err(err) => (SpliceAdmissibility::Inadmissible, Err(err)),
            };
        let _ = check_expansion_resolution(
            ExpansionState::Pending,
            admissibility,
            self.highest_revision,
            ExpansionAction::Admit,
        );
        let plan = plan.map_err(KernelError::SpliceRejected)?;
        let forwarded_token =
            KernelToken::new(source_result_event, pending.output_context_id, pending.outcome);
        let mut raw_causes = vec![source_result_event, scope_state.latest_structural_event];
        raw_causes.extend(self.latest_revision_event);
        raw_causes.extend(scope_state.structural_readers_at_current_revision.iter().copied());
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::SpliceAdmitted { scope, source_result_event, new_revision, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::AdmitSplice(AdmitSpliceEffect {
                session_id: pending.session_id,
                scope,
                source_result_event,
                new_revision,
                plan,
                forwarded_token,
            }),
        })
    }

    fn validate_reject_splice(
        &self,
        event_id: EventId,
        scope: ScopeInstanceId,
        source_result_event: EventId,
    ) -> Result<WitnessedTransition, KernelError> {
        let scope_state = self.scope(scope)?;
        let Some(pending) = self.pending_expansions.get(&source_result_event) else {
            return Err(KernelError::PendingExpansionNotFound { scope, source_result_event });
        };
        if pending.scope != scope {
            return Err(KernelError::PendingExpansionNotFound { scope, source_result_event });
        }
        let (structural_admissibility, rejection_reason) =
            match scope_state.plan_splice(pending.transition, &pending.child_workflow) {
                Ok(_) if !self.highest_revision.has_next() => (
                    SpliceAdmissibility::Admissible,
                    Some(SpliceRejectionReason::RevisionSpaceExhausted),
                ),
                Ok(_) => (SpliceAdmissibility::Admissible, None),
                Err(err) => (
                    SpliceAdmissibility::Inadmissible,
                    Some(SpliceRejectionReason::from_splice_error(err)),
                ),
            };
        let Some((ExpansionState::Rejected, reason)) = check_expansion_resolution(
            ExpansionState::Pending,
            structural_admissibility,
            self.highest_revision,
            ExpansionAction::Reject,
        )
        .zip(rejection_reason) else {
            return Err(KernelError::SpliceStillAdmissible { scope, source_result_event });
        };
        let mut raw_causes = vec![source_result_event, scope_state.latest_structural_event];
        if reason == SpliceRejectionReason::RevisionSpaceExhausted {
            raw_causes.extend(self.latest_revision_event);
        }
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::SpliceRejected { scope, source_result_event, reason, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RejectSplice {
                session_id: pending.session_id,
                scope,
                source_result_event,
            },
        })
    }

    fn validate_steering_transition(
        &self,
        event_id: EventId,
        session: Option<SessionId>,
        action: SteeringAction,
    ) -> Result<WitnessedTransition, KernelError> {
        let (current_state, anchor_event, submissions) = match session {
            None => (
                self.steering_state,
                self.latest_steering_event.or(self.root_start_event),
                &self.submissions_since_steering_event,
            ),
            Some(sid) => {
                let s = self.ensure_session_active(sid)?;
                (
                    s.record.steering_state,
                    s.latest_steering_event.or(Some(s.record.start_event)),
                    &s.submissions_since_steering_event,
                )
            }
        };
        let Some(next_state) = check_steering_transition(current_state, action) else {
            let target = match action {
                SteeringAction::Pause => CoordinatorSteeringState::Paused,
                SteeringAction::Resume => CoordinatorSteeringState::Running,
            };
            return Err(KernelError::InvalidSteeringTransition { current: current_state, target });
        };
        let mut raw_causes = Vec::new();
        raw_causes.extend(anchor_event);
        if action == SteeringAction::Pause {
            raw_causes.extend(submissions.iter().copied());
        }
        let causes = dedup_causes(&raw_causes);
        let fact = match action {
            SteeringAction::Pause => Fact::AdmissionsPaused { session, causes },
            SteeringAction::Resume => Fact::AdmissionsResumed { session, causes },
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::SetSteeringState { session, next_state },
        })
    }

    fn validate_queue_steering_guidance(
        &self,
        event_id: EventId,
        session: Option<SessionId>,
        guidance: SteeringGuidance,
    ) -> Result<WitnessedTransition, KernelError> {
        let (queue_len, anchor_event, empty_submissions) = match session {
            None => (
                self.pending_guidance.len(),
                self.latest_guidance_event.or(self.root_start_event),
                &self.empty_guidance_submissions,
            ),
            Some(sid) => {
                let s = self.ensure_session_active(sid)?;
                (
                    s.pending_guidance.len(),
                    s.latest_guidance_event.or(Some(s.record.start_event)),
                    &s.empty_guidance_submissions,
                )
            }
        };
        if !check_steering_guidance_queue_allowed(queue_len) {
            return Err(KernelError::SteeringGuidanceQueueFull {
                max: MAX_PENDING_STEERING_GUIDANCE,
            });
        }
        let mut raw_causes = Vec::new();
        raw_causes.extend(anchor_event);
        raw_causes.extend(empty_submissions.iter().copied());
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::SteeringGuidanceQueued { session, guidance: guidance.clone(), causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::QueueSteeringGuidance { session, guidance },
        })
    }

    pub(super) fn scope(&self, scope: ScopeInstanceId) -> Result<&ScopeState, KernelError> {
        self.scopes.get(&scope).ok_or(KernelError::UnknownScope(scope))
    }
}
