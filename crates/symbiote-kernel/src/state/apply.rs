//! Application of witnessed transitions and context provenance verification.

use std::collections::BTreeSet;
use std::hash::Hash;
use std::sync::Arc;

use symbiote_context::{ContextError, ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{CausalDepth, EventId};
use symbiote_petri::{GuardTag, Marking, PlaceId, PortKind, TransitionId, WorkflowNet};

use super::model::{
    AdmitSpliceEffect, CompositeParent, ContinuationState, CreateJobEffect, EnterCompositeEffect,
    ExitCompositeEffect, GuidanceConsumptionSource, JobState, PendingExpansion, ScopeState,
    ScopeWorkflowOwner, SessionState, SortedEventIds, SplicePlan, SucceedJobEffect, TokenLineage,
    TransitionEffect, UpdatePhaseEffect, VerifiedContribution, VerifiedContributionSet,
    VerifiedContributions,
};
use super::{ExecutionState, WitnessedTransition};
use crate::domain::{
    CapabilityId, CompositeEntryRejectionReason, CoordinatorSteeringState, INITIAL_REVISION_ID,
    JobLifecycle, JobPhase, KernelToken, LateNotificationCount, ROOT_SCOPE_ID, ScopeInstanceId,
    SessionId, SessionRunSalt, SessionStatus, SteeringGuidance,
};
use crate::proofs::JobDoubt;
use crate::protocol::{JobRecord, KernelError};

impl ExecutionState {
    pub(super) fn apply_witnessed(
        &mut self,
        witnessed: WitnessedTransition,
        causal_depth: CausalDepth,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let event_id = witnessed.event_id();
        match witnessed.effect {
            TransitionEffect::StartSession { session, workflow, entry_token, run_salt } => {
                self.apply_start_session(
                    event_id,
                    causal_depth,
                    session,
                    workflow,
                    entry_token,
                    run_salt,
                    verified_contributions,
                );
            }
            TransitionEffect::CompleteSession { session } => {
                self.apply_session_terminal_status(event_id, session, SessionStatus::Completed);
            }
            TransitionEffect::CancelSession { session } => {
                self.apply_session_terminal_status(event_id, session, SessionStatus::Cancelled);
            }
            TransitionEffect::UpdateSessionContext { session, context_id, .. } => {
                self.apply_update_session_context(event_id, causal_depth, session, context_id);
            }
            TransitionEffect::CreateJob(eff) => {
                self.apply_create_job(event_id, eff, causal_depth);
            }
            TransitionEffect::EnterComposite(eff) => {
                self.apply_enter_composite(event_id, causal_depth, eff, verified_contributions);
            }
            TransitionEffect::RejectCompositeEntry {
                session_id,
                parent_scope,
                parent_continuation,
                next_parent_marking,
                ..
            } => {
                self.apply_reject_composite_entry(
                    event_id,
                    session_id,
                    parent_scope,
                    parent_continuation,
                    next_parent_marking,
                );
            }
            TransitionEffect::ExitComposite(eff) => {
                self.apply_exit_composite(event_id, &eff, verified_contributions);
            }
            TransitionEffect::UpdatePhase(eff) => {
                self.apply_update_phase(event_id, eff);
            }
            TransitionEffect::RecordRetryEvidence { session_id, job } => {
                let _ = self.jobs.entry(job).and_modify(|job_state| {
                    job_state.doubt.record_evidence(event_id);
                    job_state.latest_event = event_id;
                });
                let _ = self.sessions.entry(session_id).and_modify(|s| {
                    let _ = s.all_session_events.insert(event_id);
                });
            }
            TransitionEffect::RetryJob { session_id, superseded, mut replacement_record } => {
                let _ = self.jobs.entry(superseded).and_modify(|job_state| {
                    job_state.enter_lifecycle(JobLifecycle::Retried, event_id);
                });
                replacement_record.causal_depth = causal_depth;
                self.insert_fresh_job(event_id, replacement_record);
                let _ = self.sessions.entry(session_id).and_modify(|s| {
                    let _ = s.active_gated_events.insert(event_id);
                    let _ = s.all_session_events.insert(event_id);
                });
            }
            TransitionEffect::SucceedJob(eff) => {
                self.apply_succeed_job(event_id, causal_depth, eff, verified_contributions);
            }
            TransitionEffect::RecordLateNotification {
                session_id,
                job,
                next_count,
                next_session_count,
            } => {
                let _ = self.jobs.entry(job).and_modify(|job_state| {
                    job_state.late_notifications.insert(event_id);
                    job_state.late_notification_count = next_count;
                });
                let _ = self.sessions.entry(session_id).and_modify(|s| {
                    s.record.late_notification_count = next_session_count;
                });
            }
            TransitionEffect::AdmitSplice(eff) => self.apply_admit_splice(event_id, eff),
            TransitionEffect::RejectSplice { session_id, scope, source_result_event } => {
                self.apply_reject_splice(event_id, session_id, scope, source_result_event);
            }
            TransitionEffect::SetSteeringState { session, next_state } => {
                self.apply_set_steering_state(event_id, session, next_state);
            }
            TransitionEffect::QueueSteeringGuidance { session, guidance } => {
                self.apply_queue_steering_guidance(event_id, session, guidance);
            }
        }
    }

    fn apply_session_terminal_status(
        &mut self,
        event_id: EventId,
        session: SessionId,
        status: SessionStatus,
    ) {
        let _ = self.sessions.entry(session).and_modify(|s| {
            s.record.status = status;
            let _ = s.all_session_events.insert(event_id);
        });
    }

    fn apply_update_session_context(
        &mut self,
        event_id: EventId,
        causal_depth: CausalDepth,
        session: SessionId,
        context_id: ContextId,
    ) {
        let _ = self.context_to_session.insert(context_id, session);
        let _ = self.sessions.entry(session).and_modify(|s| {
            s.advance_head_if_newer(event_id, causal_depth, context_id);
            s.latest_context_update_event = Some(event_id);
            s.context_events_since_update.clear();
            let _ = s.active_gated_events.insert(event_id);
            let _ = s.all_session_events.insert(event_id);
        });
    }

    fn apply_set_steering_state(
        &mut self,
        event_id: EventId,
        session: Option<SessionId>,
        next_state: CoordinatorSteeringState,
    ) {
        if let Some(sid) = session {
            let _ = self.sessions.entry(sid).and_modify(|s| {
                s.record.steering_state = next_state;
                s.latest_steering_event = Some(event_id);
                s.submissions_since_steering_event.clear();
                let _ = s.active_gated_events.insert(event_id);
                let _ = s.all_session_events.insert(event_id);
            });
        } else {
            self.steering_state = next_state;
            self.latest_steering_event = Some(event_id);
            self.submissions_since_steering_event.clear();
        }
    }

    fn apply_queue_steering_guidance(
        &mut self,
        event_id: EventId,
        session: Option<SessionId>,
        guidance: SteeringGuidance,
    ) {
        if let Some(sid) = session {
            let _ = self.sessions.entry(sid).and_modify(|s| {
                let _ = s.pending_guidance.try_push(guidance);
                s.latest_guidance_event = Some(event_id);
                s.empty_guidance_submissions.clear();
                let _ = s.active_gated_events.insert(event_id);
                let _ = s.all_session_events.insert(event_id);
            });
        } else {
            let _ = self.pending_guidance.try_push(guidance);
            self.latest_guidance_event = Some(event_id);
            self.empty_guidance_submissions.clear();
        }
    }

    fn apply_exit_composite(
        &mut self,
        event_id: EventId,
        eff: &ExitCompositeEffect,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let _ = self.scopes.entry(eff.child_scope).and_modify(|child_state| {
            let _ = child_state.marking.remove_at(eff.exit_place, eff.exit_token_index);
            child_state.output_state = eff.next_output_state;
        });
        let _ = self.scopes.entry(eff.parent_scope).and_modify(|parent_state| {
            parent_state.emit_tokens(
                eff.parent_continuation,
                &eff.parent_outputs,
                eff.parent_output_token,
            );
        });
        let _ = self.sessions.entry(eff.session_id).and_modify(|s| {
            let _ = s.all_session_events.insert(event_id);
        });
        drop(self.token_lineage.insert(
            event_id,
            TokenLineage {
                context_id: *eff.parent_output_token.data(),
                dep_origins: vec![eff.exit_token_origin],
                is_passthrough: true,
                verified_contributions,
            },
        ));
    }

    fn apply_update_phase(&mut self, event_id: EventId, eff: UpdatePhaseEffect) {
        let mut submitted = false;
        let consumed = match eff.guidance_source {
            GuidanceConsumptionSource::None => Vec::new(),
            GuidanceConsumptionSource::Global => self.pending_guidance.take_all(),
            GuidanceConsumptionSource::Session(sid) => {
                self.sessions.get_mut(&sid).map_or_else(Vec::new, |s| s.pending_guidance.take_all())
            }
        };
        let _ = self.jobs.entry(eff.job).and_modify(|job_state| {
            let was_created = job_state.record.phase() == JobPhase::Created;
            job_state.enter_lifecycle(eff.next_lifecycle, event_id);
            if was_created && eff.next_lifecycle.phase() == JobPhase::Submitted {
                submitted = true;
                job_state.record.deadline_epoch_ms = eff.deadline_epoch_ms;
                job_state.record.producer_descriptor_id = eff.producer_descriptor_id;
                job_state.consumed_guidance = consumed;
            }
        });
        let _ = self.sessions.entry(eff.session_id).and_modify(|s| {
            let _ = s.all_session_events.insert(event_id);
            if submitted {
                let _ = s.active_gated_events.insert(event_id);
                let _ = s.submissions_since_steering_event.insert(event_id);
                if eff.guidance_source == GuidanceConsumptionSource::Session(eff.session_id) {
                    s.latest_guidance_event = Some(event_id);
                } else {
                    let _ = s.empty_guidance_submissions.insert(event_id);
                }
            }
        });
        if submitted {
            let _ = self.submissions_since_steering_event.insert(event_id);
            match eff.guidance_source {
                GuidanceConsumptionSource::Global => {
                    self.latest_guidance_event = Some(event_id);
                }
                GuidanceConsumptionSource::None => {
                    let _ = self.empty_guidance_submissions.insert(event_id);
                }
                GuidanceConsumptionSource::Session(_) => {}
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal effect applier passes verified StartSession fields directly"
    )]
    fn apply_start_session(
        &mut self,
        event_id: EventId,
        causal_depth: CausalDepth,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        entry_token: KernelToken,
        run_salt: Option<SessionRunSalt>,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let initial_context_id = *entry_token.data();
        if self.root_initial_workflow.is_none() {
            let marking = workflow.initial_marking(entry_token);
            self.first_session = Some(session);
            self.root_start_event = Some(event_id);
            self.root_initial_workflow = Some(workflow.clone());
            self.highest_revision = INITIAL_REVISION_ID;
            self.latest_revision_event = None;
            drop(
                self.scopes.insert(
                    ROOT_SCOPE_ID,
                    ScopeState::new(None, None, workflow, marking, event_id),
                ),
            );
        } else {
            let _ = self.scopes.entry(ROOT_SCOPE_ID).and_modify(|root| {
                let entry_place = root.active_workflow.entry();
                root.marking.push(entry_place, entry_token);
            });
        }
        drop(self.sessions.insert(
            session,
            SessionState::new(session, initial_context_id, run_salt, event_id, causal_depth),
        ));
        let _ = self.context_to_session.insert(initial_context_id, session);
        drop(self.token_lineage.insert(
            event_id,
            TokenLineage {
                context_id: initial_context_id,
                dep_origins: Vec::new(),
                is_passthrough: false,
                verified_contributions,
            },
        ));
    }

    fn apply_create_job(
        &mut self,
        event_id: EventId,
        eff: CreateJobEffect,
        causal_depth: CausalDepth,
    ) {
        let _ = self.scopes.entry(eff.scope).and_modify(|s| {
            s.set_marking_for(eff.owner, eff.next_marking);
            let _ = s.structural_readers_at_current_revision.insert(event_id);
        });
        let _ = self.sessions.entry(eff.session_id).and_modify(|s| {
            let _ = s.active_gated_events.insert(event_id);
            let _ = s.all_session_events.insert(event_id);
        });
        self.insert_fresh_job(
            event_id,
            JobRecord {
                job_id: eff.job,
                session_id: eff.session_id,
                scope: eff.scope,
                revision: eff.revision,
                transition: eff.transition,
                capability: eff.capability,
                lifecycle: JobLifecycle::Created,
                input_tokens: eff.input_tokens,
                causal_depth,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            },
        );
    }

    fn apply_enter_composite(
        &mut self,
        event_id: EventId,
        causal_depth: CausalDepth,
        eff: EnterCompositeEffect,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let entry_context_id = *eff.entry_token.data();
        let dep_origins: Vec<EventId> = eff
            .consumed_pairs
            .iter()
            .filter(|(kind, _)| *kind == PortKind::Dependency)
            .map(|(_, token)| *token.origin())
            .collect();
        let _ = self.context_to_session.insert(entry_context_id, eff.session_id);
        let _ = self.sessions.entry(eff.session_id).and_modify(|s| {
            s.advance_head_if_newer(event_id, causal_depth, entry_context_id);
            let _ = s.context_events_since_update.insert(event_id);
            let _ = s.active_gated_events.insert(event_id);
            let _ = s.all_session_events.insert(event_id);
        });
        drop(self.token_lineage.insert(
            event_id,
            TokenLineage {
                context_id: entry_context_id,
                dep_origins,
                is_passthrough: true,
                verified_contributions,
            },
        ));
        let _ = self.scopes.entry(eff.parent_scope).and_modify(|parent_state| {
            parent_state.set_marking_for(eff.parent_continuation, eff.next_parent_marking);
            let _ = parent_state.structural_readers_at_current_revision.insert(event_id);
        });
        let child_marking = eff.child_workflow.initial_marking(eff.entry_token);
        drop(self.scopes.insert(
            eff.child_scope,
            ScopeState::new(
                Some(eff.session_id),
                Some(CompositeParent {
                    session_id: eff.session_id,
                    parent_scope: eff.parent_scope,
                    parent_continuation: eff.parent_continuation,
                    parent_transition: eff.transition,
                    enter_event: event_id,
                }),
                eff.child_workflow,
                child_marking,
                event_id,
            ),
        ));
    }

    fn apply_reject_composite_entry(
        &mut self,
        event_id: EventId,
        session_id: SessionId,
        parent_scope: ScopeInstanceId,
        parent_continuation: ScopeWorkflowOwner,
        next_parent_marking: Marking<KernelToken>,
    ) {
        let _ = self.scopes.entry(parent_scope).and_modify(|parent_state| {
            parent_state.set_marking_for(parent_continuation, next_parent_marking);
            let _ = parent_state.structural_readers_at_current_revision.insert(event_id);
        });
        let _ = self.sessions.entry(session_id).and_modify(|s| {
            let _ = s.active_gated_events.insert(event_id);
            let _ = s.all_session_events.insert(event_id);
        });
    }

    fn insert_fresh_job(&mut self, event_id: EventId, record: JobRecord) {
        let job = record.job_id;
        drop(self.jobs.insert(
            job,
            JobState {
                record,
                latest_event: event_id,
                doubt: JobDoubt::none(),
                late_notifications: SortedEventIds::default(),
                late_notification_count: LateNotificationCount::ZERO,
                consumed_guidance: Vec::new(),
            },
        ));
    }

    fn apply_succeed_job(
        &mut self,
        event_id: EventId,
        causal_depth: CausalDepth,
        eff: SucceedJobEffect,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let mut dep_origins = Vec::new();
        let _ = self.jobs.entry(eff.job).and_modify(|job_state| {
            job_state.enter_lifecycle(eff.next_lifecycle, event_id);
            dep_origins = job_state
                .record
                .input_tokens
                .iter()
                .filter(|(kind, _)| *kind == PortKind::Dependency)
                .map(|(_, token)| *token.origin())
                .collect();
        });
        let _ = self.context_to_session.insert(eff.output_context_id, eff.session_id);
        let _ = self.sessions.entry(eff.session_id).and_modify(|s| {
            s.advance_head_if_newer(event_id, causal_depth, eff.output_context_id);
            let _ = s.context_events_since_update.insert(event_id);
            let _ = s.all_session_events.insert(event_id);
        });
        drop(self.token_lineage.insert(
            event_id,
            TokenLineage {
                context_id: eff.output_context_id,
                dep_origins,
                is_passthrough: false,
                verified_contributions,
            },
        ));
        if let Some(child_workflow) = eff.proposed_expansion {
            drop(self.pending_expansions.insert(
                event_id,
                PendingExpansion {
                    session_id: eff.session_id,
                    scope: eff.scope,
                    transition: eff.transition,
                    outcome: eff.outcome,
                    output_context_id: eff.output_context_id,
                    child_workflow,
                },
            ));
        } else {
            let token = KernelToken::new(event_id, eff.output_context_id, eff.outcome);
            let _ = self.scopes.entry(eff.scope).and_modify(|scope_state| {
                scope_state.emit_tokens(eff.owner, &eff.output_places, token);
            });
        }
    }

    fn apply_admit_splice(&mut self, event_id: EventId, eff: AdmitSpliceEffect) {
        drop(self.pending_expansions.remove(&eff.source_result_event));
        self.highest_revision = eff.new_revision;
        self.latest_revision_event = Some(event_id);
        let _ = self.sessions.entry(eff.session_id).and_modify(|s| {
            let _ = s.all_session_events.insert(event_id);
        });
        let _ = self.scopes.entry(eff.scope).and_modify(|scope_state| {
            match eff.plan {
                SplicePlan::Structural { owner: ScopeWorkflowOwner::Active, target, spliced } => {
                    let spliced_entry = spliced.spliced_entry();
                    let (next_workflow, _, _, transition_map) = spliced.into_parts();
                    for tr in
                        transition_map.values().filter_map(|&id| next_workflow.net().transition(id))
                    {
                        drop(scope_state.declared_outputs.insert(tr.id(), tr.outputs().to_vec()));
                    }
                    scope_state.active_workflow = next_workflow;
                    let _ = scope_state.spliced_targets.insert(target);
                    scope_state.marking.push(spliced_entry, eff.forwarded_token);
                }
                SplicePlan::Structural {
                    owner: ScopeWorkflowOwner::Continuation(slot),
                    target,
                    spliced,
                } => {
                    let spliced_entry = spliced.spliced_entry();
                    let (next_workflow, _, _, transition_map) = spliced.into_parts();
                    for tr in
                        transition_map.values().filter_map(|&id| next_workflow.net().transition(id))
                    {
                        drop(scope_state.declared_outputs.insert(tr.id(), tr.outputs().to_vec()));
                        let _ = scope_state.continuation_transitions.insert(tr.id(), slot);
                    }
                    let cont = scope_state.continuations.get_mut(slot);
                    cont.workflow = next_workflow;
                    let _ = cont.spliced_targets.insert(target);
                    cont.marking.push(spliced_entry, eff.forwarded_token);
                }
                SplicePlan::Isolated { owner, isolated } => {
                    let (cont_wf, target_outputs, _, _) = isolated.into_parts();
                    let new_transitions: Vec<(TransitionId, Vec<PlaceId>)> = cont_wf
                        .net()
                        .transitions()
                        .iter()
                        .map(|tr| (tr.id(), tr.outputs().to_vec()))
                        .collect();
                    let marking = cont_wf.initial_marking(eff.forwarded_token);
                    let slot = scope_state.continuations.push(
                        eff.new_revision,
                        ContinuationState {
                            workflow: cont_wf,
                            marking,
                            target_owner: owner,
                            target_outputs,
                            spliced_targets: BTreeSet::new(),
                        },
                    );
                    for (tr_id, outputs) in new_transitions {
                        drop(scope_state.declared_outputs.insert(tr_id, outputs));
                        let _ = scope_state.continuation_transitions.insert(tr_id, slot);
                    }
                }
            }
            scope_state.active_revision = eff.new_revision;
            scope_state.latest_structural_event = event_id;
            scope_state.structural_readers_at_current_revision.clear();
        });
    }

    fn apply_reject_splice(
        &mut self,
        event_id: EventId,
        session_id: SessionId,
        scope: ScopeInstanceId,
        source_result_event: EventId,
    ) {
        drop(self.pending_expansions.remove(&source_result_event));
        let _ = self.scopes.entry(scope).and_modify(|scope_state| {
            let _ = scope_state.structural_readers_at_current_revision.insert(event_id);
        });
        let _ = self.sessions.entry(session_id).and_modify(|s| {
            let _ = s.all_session_events.insert(event_id);
        });
    }

    pub(super) fn verify_witnessed_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        &self,
        witnessed: &WitnessedTransition,
        contexts: &ContextStore<Item>,
    ) -> Result<Option<VerifiedContributions>, KernelError> {
        match &witnessed.effect {
            TransitionEffect::StartSession { entry_token, .. } => {
                let ctx_id = *entry_token.data();
                let Some(ctx) = contexts.get(ctx_id) else {
                    return Err(KernelError::MissingContext(ctx_id));
                };
                let entries = if ctx.is_empty() {
                    Arc::from([])
                } else {
                    Arc::from([VerifiedContribution {
                        event_id: witnessed.event_id,
                        context_id: ctx_id,
                        delta_start: 0,
                        delta_end: ctx.len(),
                    }])
                };
                Ok(Some(VerifiedContributionSet {
                    witness: contexts.provenance_witness(),
                    entries,
                }))
            }
            TransitionEffect::UpdateSessionContext { session, previous_head, context_id } => {
                Self::verify_session_context_update(*session, *previous_head, *context_id, contexts)
            }
            TransitionEffect::EnterComposite(eff) => {
                let supplied_id = *eff.entry_token.data();
                let Some(supplied_ctx) = contexts.get(supplied_id) else {
                    return Err(KernelError::MissingContext(supplied_id));
                };
                let (expected_ctx, contribs) = self
                    .join_dependency_contexts_with_contributions(&eff.consumed_pairs, contexts)?;
                if *supplied_ctx != expected_ctx {
                    return Err(KernelError::CompositeEntryContextMismatch {
                        expected: contexts.find_id(&expected_ctx),
                        supplied: supplied_id,
                    });
                }
                Ok(contribs)
            }
            TransitionEffect::RejectCompositeEntry {
                parent_scope,
                transition,
                consumed_pairs,
                reason,
                ..
            } => match reason {
                CompositeEntryRejectionReason::ContextLimitExceeded => {
                    match self.check_dependency_join_bounds(consumed_pairs, contexts) {
                        Err(KernelError::Context(ContextError::LimitExceeded)) => Ok(None),
                        Err(err) => Err(err),
                        Ok(()) => Err(KernelError::CompositeEntryStillAdmissible {
                            scope: *parent_scope,
                            transition: *transition,
                        }),
                    }
                }
                CompositeEntryRejectionReason::RecordTooLarge => {
                    match self.check_dependency_join_bounds(consumed_pairs, contexts) {
                        Ok(()) | Err(KernelError::Context(ContextError::ByteLimitExceeded)) => {
                            Ok(None)
                        }
                        Err(err) => Err(err),
                    }
                }
                CompositeEntryRejectionReason::InvalidRecord => {
                    self.check_dependency_join_bounds(consumed_pairs, contexts).map(|()| None)
                }
            },
            TransitionEffect::ExitComposite(eff) => Ok(self
                .token_lineage
                .get(&eff.exit_token_origin)
                .and_then(|lineage| lineage.verified_contributions.as_ref())
                .filter(|contribs| contribs.is_valid_for(contexts))
                .cloned()),
            TransitionEffect::SucceedJob(eff) => {
                self.verify_succeed_job_contexts(witnessed.event_id, eff, contexts)
            }
            TransitionEffect::CompleteSession { .. }
            | TransitionEffect::CancelSession { .. }
            | TransitionEffect::CreateJob(_)
            | TransitionEffect::UpdatePhase { .. }
            | TransitionEffect::RecordRetryEvidence { .. }
            | TransitionEffect::RetryJob { .. }
            | TransitionEffect::RecordLateNotification { .. }
            | TransitionEffect::AdmitSplice(_)
            | TransitionEffect::RejectSplice { .. }
            | TransitionEffect::SetSteeringState { .. }
            | TransitionEffect::QueueSteeringGuidance { .. } => Ok(None),
        }
    }

    fn verify_session_context_update<Item: Clone + Eq + Hash + ContextItemBytes>(
        session: SessionId,
        previous_head: ContextId,
        context_id: ContextId,
        contexts: &ContextStore<Item>,
    ) -> Result<Option<VerifiedContributions>, KernelError> {
        let Some(prev_ctx) = contexts.get(previous_head) else {
            return Err(KernelError::MissingContext(previous_head));
        };
        let Some(next_ctx) = contexts.get(context_id) else {
            return Err(KernelError::MissingContext(context_id));
        };
        if !next_ctx.items().starts_with(prev_ctx.items()) {
            return Err(KernelError::SessionContextNotMonotonic {
                session,
                head: previous_head,
                supplied: context_id,
            });
        }
        Ok(None)
    }

    fn verify_succeed_job_contexts<Item: Clone + Eq + ContextItemBytes>(
        &self,
        event_id: EventId,
        eff: &SucceedJobEffect,
        contexts: &ContextStore<Item>,
    ) -> Result<Option<VerifiedContributions>, KernelError> {
        let Some(output_ctx) = contexts.get(eff.output_context_id) else {
            return Err(KernelError::MissingContext(eff.output_context_id));
        };
        let input_tokens = self
            .jobs
            .get(&eff.job)
            .map_or(&[][..], |job_state| job_state.record.input_tokens.as_slice());
        let (derived_ctx, parent_contribs) =
            self.join_dependency_contexts_with_contributions(input_tokens, contexts)?;
        if !output_ctx.items().starts_with(derived_ctx.items()) {
            return Err(KernelError::JobOutputNotMonotonic {
                job: eff.job,
                output_context_id: eff.output_context_id,
            });
        }
        let next_contribs = parent_contribs.map(|parent| {
            let entries = if output_ctx.len() == derived_ctx.len() {
                parent.entries
            } else {
                let mut next = parent.entries.to_vec();
                next.push(VerifiedContribution {
                    event_id,
                    context_id: eff.output_context_id,
                    delta_start: derived_ctx.len(),
                    delta_end: output_ctx.len(),
                });
                Arc::from(next)
            };
            VerifiedContributionSet { witness: contexts.provenance_witness(), entries }
        });
        Ok(next_contribs)
    }
}
