//! Read-only `ExecutionView` inspection, readiness queries, and scope rollups.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_context::{ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{EventId, EventLog};
use symbiote_petri::{GuardTag, InputPort, Marking, WorkflowNet};

use super::ExecutionState;
use super::context_join::derive_composite_entry_outcome;
use super::matching::{consume_enabled_inputs, find_matching_indices_for_session};
use super::model::SessionState;
#[cfg(doc)]
use crate::domain::SessionStatus;
use crate::domain::{
    CapabilityId, CoordinatorSteeringState, JobId, JobPhase, KernelToken, LateNotificationCount,
    ROOT_SCOPE_ID, RetryEvidenceCount, RetrySafetyEvidence, RevisionId, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, SessionId, SessionLateNotificationCount, SessionRunSalt,
    SpliceAdmissibility, SteeringGuidance,
};
use crate::proofs::check_splice_admissibility;
use crate::protocol::{
    CompositeEntryInput, CreatedJobSummary, Fact, JobRecord, KernelError, ReadyTransition,
    ScopeRollup, SessionRecord, UnmatchedDataToken,
};

/// Read-only view over [`ExecutionState`] for scheduling, inspection, and scope rollup.
#[derive(Debug, Clone, Copy)]
pub struct ExecutionView<'a> {
    pub(super) state: &'a ExecutionState,
}

impl<'a> ExecutionView<'a> {
    /// Return the first started `SessionId`, or `None` before `StartSession`.
    #[inline]
    #[must_use]
    pub const fn session_id(&self) -> Option<SessionId> {
        self.state.first_session
    }

    /// Return all started [`SessionRecord`]s in ascending `SessionId` order.
    #[must_use]
    pub fn sessions(&self) -> Vec<&'a SessionRecord> {
        self.state.sessions.values().map(|s| &s.record).collect()
    }

    /// Borrow the derived [`SessionRecord`] for `session`, if it exists.
    #[inline]
    #[must_use]
    pub fn session(&self, session: SessionId) -> Option<&'a SessionRecord> {
        self.state.sessions.get(&session).map(|s| &s.record)
    }

    /// Return all `SessionId`s currently in [`SessionStatus::Active`] in ascending order.
    #[must_use]
    pub fn active_sessions(&self) -> Vec<SessionId> {
        self.state
            .sessions
            .values()
            .filter(|s| s.record.status.is_active())
            .map(|s| s.record.session_id)
            .collect()
    }

    /// Return the current mutable head `ContextId` of `session`, if it exists.
    #[inline]
    #[must_use]
    pub fn session_head(&self, session: SessionId) -> Option<ContextId> {
        self.state.sessions.get(&session).map(|s| s.record.head)
    }

    /// Resolve a registered `ContextId` back to its owning `SessionId` in `O(log S)`.
    #[inline]
    #[must_use]
    pub fn session_for_context(&self, context_id: ContextId) -> Option<SessionId> {
        self.state.context_to_session.get(&context_id).copied()
    }

    /// Resolve any colored `Token`'s `ContextId` to `(owning SessionId, current session head ContextId)`.
    #[inline]
    #[must_use]
    pub fn session_head_for_context(
        &self,
        context_id: ContextId,
    ) -> Option<(SessionId, ContextId)> {
        self.session_for_context(context_id)
            .and_then(|session_id| self.session_head(session_id).map(|head| (session_id, head)))
    }

    /// Borrow the total reverse mapping from every registered `ContextId` to its owning `SessionId`.
    #[inline]
    #[must_use]
    pub const fn context_owners(&self) -> &'a BTreeMap<ContextId, SessionId> {
        &self.state.context_to_session
    }

    /// Return the persisted [`SessionRunSalt`] from the first `StartSession`, if any.
    #[inline]
    #[must_use]
    pub fn run_salt(&self) -> Option<SessionRunSalt> {
        self.state
            .first_session
            .and_then(|sid| self.state.sessions.get(&sid))
            .and_then(|s| s.record.run_salt)
    }

    /// Return the active global durable [`CoordinatorSteeringState`] controlling `Job` admissions.
    #[inline]
    #[must_use]
    pub const fn steering_state(&self) -> CoordinatorSteeringState {
        self.state.steering_state
    }

    /// Return the per-`Session` durable [`CoordinatorSteeringState`] for `session`, if it exists.
    #[inline]
    #[must_use]
    pub fn session_steering_state(&self, session: SessionId) -> Option<CoordinatorSteeringState> {
        self.state.sessions.get(&session).map(|s| s.record.steering_state)
    }

    /// Borrow the FIFO slice of unconsumed global [`SteeringGuidance`] entries queued for the next
    /// submitted `Job`.
    #[inline]
    #[must_use]
    pub fn pending_guidance(&self) -> &'a [SteeringGuidance] {
        self.state.pending_guidance.as_slice()
    }

    /// Borrow the FIFO slice of unconsumed per-`Session` [`SteeringGuidance`] entries queued for
    /// `session`, or an empty slice when unknown or empty.
    #[inline]
    #[must_use]
    pub fn session_pending_guidance(&self, session: SessionId) -> &'a [SteeringGuidance] {
        self.state.sessions.get(&session).map_or(&[], |s| s.pending_guidance.as_slice())
    }

    /// Borrow the FIFO slice of [`SteeringGuidance`] entries durably consumed when `job`
    /// was submitted, or an empty slice when unknown or none were consumed.
    #[inline]
    #[must_use]
    pub fn job_consumed_guidance(&self, job: JobId) -> &'a [SteeringGuidance] {
        self.state.jobs.get(&job).map_or(&[], |j| j.consumed_guidance.as_slice())
    }

    /// Return the exact, replay-order-independent count of admitted `Job`s.
    ///
    /// Admitted phases are `Submitted`, `Running`, `InDoubt`, and `CancelObserved`.
    #[must_use]
    pub fn admission_count(&self) -> usize {
        self.state.jobs.values().filter(|j| j.record.phase().is_admitted()).count()
    }

    /// Return all `Job`s currently in `JobPhase::Created` in ascending `JobId` order.
    #[must_use]
    pub fn created_jobs(&self) -> Vec<CreatedJobSummary> {
        self.state
            .jobs
            .values()
            .filter(|j| j.record.phase() == JobPhase::Created)
            .map(|j| CreatedJobSummary {
                job_id: j.record.job_id,
                session_id: j.record.session_id,
                scope: j.record.scope,
                revision: j.record.revision,
                transition: j.record.transition,
                capability: j.record.capability,
                causal_depth: j.record.causal_depth,
            })
            .collect()
    }

    /// Return all `Job`s in `JobPhase::Created` whose owning `Session` is `Active` and
    /// unpaused (`CoordinatorSteeringState::Running`), in ascending `JobId` order.
    #[must_use]
    pub fn submittable_created_jobs(&self) -> Vec<CreatedJobSummary> {
        self.created_jobs()
            .into_iter()
            .filter(|job| {
                self.state.sessions.get(&job.session_id).is_some_and(|s| {
                    s.record.status.is_active() && s.record.steering_state.allows_admissions()
                })
            })
            .collect()
    }

    /// Return all `Job`s currently in `JobPhase::Created` belonging to `session` in ascending `JobId` order.
    #[must_use]
    pub fn session_created_jobs(&self, session: SessionId) -> Vec<CreatedJobSummary> {
        self.created_jobs().into_iter().filter(|j| j.session_id == session).collect()
    }

    /// Return all open (`Created` through `CancelObserved`) `JobId`s belonging to `session` in ascending order.
    #[must_use]
    pub fn session_open_jobs(&self, session: SessionId) -> Vec<JobId> {
        self.state
            .jobs
            .values()
            .filter(|j| j.record.session_id == session && j.record.phase().is_open())
            .map(|j| j.record.job_id)
            .collect()
    }

    /// Return all enabled atomic `Transition`s across all scopes with concrete indices.
    #[must_use]
    pub fn ready_atomic_transitions(&self) -> Vec<ReadyTransition> {
        self.ready_transitions_by_kind(true)
    }

    /// Return all enabled composite `Transition`s across all scopes ready for `EnterComposite`.
    #[must_use]
    pub fn ready_composite_entries(&self) -> Vec<ReadyTransition> {
        self.ready_transitions_by_kind(false)
    }

    /// Return child scopes that currently hold at least one `Token` on `exit`.
    #[must_use]
    pub fn ready_composite_exits(&self) -> Vec<(ScopeInstanceId, usize)> {
        let mut ready = Vec::new();
        for (&scope_id, scope_state) in &self.state.scopes {
            if scope_state.parent.is_none() {
                continue;
            }
            if scope_state.marking.count_at(scope_state.active_workflow.exit()) > 0 {
                ready.push((scope_id, 0));
            }
        }
        ready
    }

    /// Return all pending `(ScopeInstanceId, EventId)` expansions awaiting `AdmitSplice` or `RejectSplice`.
    #[must_use]
    pub fn pending_expansions(&self) -> Vec<(ScopeInstanceId, EventId)> {
        let mut out: Vec<(ScopeInstanceId, EventId)> =
            self.state.pending_expansions.iter().map(|(&eid, p)| (p.scope, eid)).collect();
        out.sort();
        out
    }

    /// Check whether a pending `Splice` in `scope` is currently admissible against the active `WorkflowNet`.
    ///
    /// Returns `None` when `scope` does not exist or `source_result_event` is not a
    /// pending expansion owned by `scope`.
    #[must_use]
    pub fn pending_splice_admissibility(
        &self,
        scope: ScopeInstanceId,
        source_result_event: EventId,
    ) -> Option<SpliceAdmissibility> {
        let scope_state = self.state.scopes.get(&scope)?;
        let pending = self.state.pending_expansions.get(&source_result_event)?;
        if pending.scope != scope {
            return None;
        }
        let structural = match scope_state.plan_splice(pending.transition, &pending.child_workflow)
        {
            Ok(_) => SpliceAdmissibility::Admissible,
            Err(_) => SpliceAdmissibility::Inadmissible,
        };
        Some(check_splice_admissibility(structural, self.state.highest_revision))
    }

    /// Return all data tokens belonging to `Active` `Session`s sitting on places where
    /// every outgoing arc is guarded and no outgoing guard matches the token's `GuardTag`.
    #[must_use]
    pub fn unmatched_guarded_tokens(&self) -> Vec<UnmatchedDataToken> {
        let mut unmatched = Vec::new();
        for (&scope_id, scope_state) in &self.state.scopes {
            collect_unmatched_guarded_tokens(
                scope_id,
                &scope_state.active_workflow,
                &scope_state.marking,
                &self.state.sessions,
                &self.state.context_to_session,
                &mut unmatched,
            );
            for cont in scope_state.continuations.values() {
                collect_unmatched_guarded_tokens(
                    scope_id,
                    &cont.workflow,
                    &cont.marking,
                    &self.state.sessions,
                    &self.state.context_to_session,
                    &mut unmatched,
                );
            }
        }
        unmatched
    }

    /// Return hierarchical observability rollups for every `ScopeInstance` in ascending ID order.
    #[must_use]
    pub fn scope_rollup(&self) -> Vec<ScopeRollup> {
        let root_exited = self.is_root_exited();
        let active_scopes = self.active_work_scopes();
        self.state
            .scopes
            .iter()
            .map(|(&scope_id, scope_state)| {
                let mut open_jobs = 0;
                let mut completed_jobs = 0;
                for job in self.state.jobs.values() {
                    if job.record.scope == scope_id {
                        if job.record.phase().is_open() {
                            open_jobs += 1;
                        } else {
                            completed_jobs += 1;
                        }
                    }
                }
                let parent = scope_state.parent.as_ref().map(|p| p.parent_scope);
                let output_state = if parent.is_none() {
                    if root_exited { ScopeOutputState::Returned } else { ScopeOutputState::Pending }
                } else {
                    scope_state.output_state
                };
                let drain_state = if active_scopes.contains(&scope_id) {
                    ScopeDrainState::Active
                } else {
                    ScopeDrainState::Drained
                };
                ScopeRollup {
                    scope_id,
                    session_id: scope_state.session_id,
                    parent,
                    revision: scope_state.active_revision,
                    open_jobs,
                    completed_jobs,
                    output_state,
                    drain_state,
                }
            })
            .collect()
    }

    /// Return the current [`ScopeOutputState`] for `scope`, if it exists.
    #[must_use]
    pub fn scope_output_state(&self, scope: ScopeInstanceId) -> Option<ScopeOutputState> {
        let scope_state = self.state.scopes.get(&scope)?;
        if scope_state.parent.is_none() {
            if self.is_root_exited() {
                Some(ScopeOutputState::Returned)
            } else {
                Some(ScopeOutputState::Pending)
            }
        } else {
            Some(scope_state.output_state)
        }
    }

    /// Return `true` when at least one `Token` has reached the root `WorkflowNet`'s `exit` place.
    #[must_use]
    pub fn is_root_exited(&self) -> bool {
        !self.root_exit_tokens().is_empty()
    }

    /// Return all `Token`s currently residing on the root `WorkflowNet`'s `exit` place
    /// that belong to `session`.
    #[must_use]
    pub fn session_exit_tokens(&self, session: SessionId) -> Vec<KernelToken> {
        self.root_exit_tokens()
            .into_iter()
            .filter(|tok| self.session_for_context(*tok.data()) == Some(session))
            .collect()
    }

    /// Return `true` when at least one `Token` owned by `session` has reached the root `exit` place.
    #[must_use]
    pub fn is_session_exited(&self, session: SessionId) -> bool {
        !self.session_exit_tokens(session).is_empty()
    }

    /// Return the exact, replay-order-independent count of admitted `Job`s belonging to `session`.
    #[must_use]
    pub fn session_admission_count(&self, session: SessionId) -> usize {
        self.state
            .jobs
            .values()
            .filter(|j| j.record.session_id == session && j.record.phase().is_admitted())
            .count()
    }

    /// Return `true` when `session` has any ready atomic `Transition`, ready composite entry,
    /// ready child composite exit, or pending `Splice` expansion.
    #[must_use]
    pub fn session_has_ready_work(&self, session: SessionId) -> bool {
        if self.ready_atomic_transitions().iter().any(|r| r.session_id == session) {
            return true;
        }
        if self.ready_composite_entries().iter().any(|r| r.session_id == session) {
            return true;
        }
        if self.ready_composite_exits().iter().any(|&(scope_id, _)| {
            self.state.scopes.get(&scope_id).and_then(|s| s.session_id) == Some(session)
        }) {
            return true;
        }
        self.state.pending_expansions.values().any(|p| p.session_id == session)
    }

    /// Return `true` when `session` has zero open `Job`s, ready transitions, ready composite
    /// exits, pending `Splice`s, or unmatched guarded `Token`s.
    #[must_use]
    pub fn is_session_drained(&self, session: SessionId) -> bool {
        let has_open_job = self
            .state
            .jobs
            .values()
            .any(|j| j.record.session_id == session && j.record.phase().is_open());
        if has_open_job || self.session_has_ready_work(session) {
            return false;
        }
        !self.unmatched_guarded_tokens().iter().any(|t| t.session_id == session)
    }

    /// Return `true` when `session` is `Active`, holds at least one root `exit` `Token`,
    /// and has drained all its work.
    #[must_use]
    pub fn is_session_ready_to_complete(&self, session: SessionId) -> bool {
        self.state.sessions.get(&session).is_some_and(|s| s.record.status.is_active())
            && self.is_session_exited(session)
            && self.is_session_drained(session)
    }

    /// Return `true` when every `ScopeInstance` has zero open `Job`s, ready
    /// transitions or exits, pending `Splice`s, or unmatched guarded `Token`s.
    #[must_use]
    pub fn is_all_scopes_drained(&self) -> bool {
        self.active_work_scopes().is_empty()
    }

    /// Return all `Token`s currently residing on the root `WorkflowNet`'s `exit` place.
    #[must_use]
    pub fn root_exit_tokens(&self) -> Vec<KernelToken> {
        let Some(root) = self.state.scopes.get(&ROOT_SCOPE_ID) else {
            return Vec::new();
        };
        root.marking.tokens_at(root.active_workflow.exit()).to_vec()
    }

    /// Borrow the derived [`JobRecord`] for `job`, if it exists.
    #[inline]
    #[must_use]
    pub fn job(&self, job: JobId) -> Option<&'a JobRecord> {
        self.state.jobs.get(&job).map(|j| &j.record)
    }

    /// Return the accepted `Fact::CancelRequested` `EventId` for `job`, if cancellation was requested.
    #[inline]
    #[must_use]
    pub fn cancel_requested_event(&self, job: JobId) -> Option<EventId> {
        self.state.jobs.get(&job).and_then(|j| j.record.cancel_requested_event())
    }

    /// Return the current active `RevisionId` for `scope`, if it exists.
    #[inline]
    #[must_use]
    pub fn scope_revision(&self, scope: ScopeInstanceId) -> Option<RevisionId> {
        self.state.scopes.get(&scope).map(|s| s.active_revision)
    }

    /// Return the highest `RevisionId` assigned across all scopes in this `ExecutionState`.
    #[inline]
    #[must_use]
    pub const fn highest_revision(&self) -> RevisionId {
        self.state.highest_revision
    }

    /// Borrow the current active `WorkflowNet` for `scope`, if it exists.
    #[inline]
    #[must_use]
    pub fn scope_workflow(
        &self,
        scope: ScopeInstanceId,
    ) -> Option<&'a WorkflowNet<CapabilityId, GuardTag>> {
        self.state.scopes.get(&scope).map(|s| &s.active_workflow)
    }

    /// Return all active isolated sibling-splice continuation `WorkflowNet`s in `scope`,
    /// ordered by ascending `RevisionId`.
    #[must_use]
    pub fn scope_continuations(
        &self,
        scope: ScopeInstanceId,
    ) -> Vec<(RevisionId, &'a WorkflowNet<CapabilityId, GuardTag>)> {
        self.state.scopes.get(&scope).map_or_else(Vec::new, |s| {
            s.continuations.iter().map(|(rev, cont)| (rev, &cont.workflow)).collect()
        })
    }

    /// Borrow the current `Marking` for an isolated sibling-splice continuation at `revision`
    /// in `scope`, if it exists.
    #[inline]
    #[must_use]
    pub fn scope_continuation_marking(
        &self,
        scope: ScopeInstanceId,
        revision: RevisionId,
    ) -> Option<&'a Marking<KernelToken>> {
        self.state
            .scopes
            .get(&scope)
            .and_then(|s| s.continuations.get_by_revision(revision))
            .map(|c| &c.marking)
    }

    /// Borrow the current `Marking` for `scope`, if it exists.
    #[inline]
    #[must_use]
    pub fn scope_marking(&self, scope: ScopeInstanceId) -> Option<&'a Marking<KernelToken>> {
        self.state.scopes.get(&scope).map(|s| &s.marking)
    }

    /// Return the `EventId`s of recorded late notifications for `job` in canonical ascending order.
    #[inline]
    #[must_use]
    pub fn late_notifications(&self, job: JobId) -> &'a [EventId] {
        self.state.jobs.get(&job).map_or(&[], |j| j.late_notifications.as_slice())
    }

    /// Return the bounded [`LateNotificationCount`] recorded for `job`, or `None` if unknown.
    #[inline]
    #[must_use]
    pub fn late_notification_count(&self, job: JobId) -> Option<LateNotificationCount> {
        self.state.jobs.get(&job).map(|j| j.late_notification_count)
    }

    /// Return the bounded [`SessionLateNotificationCount`] recorded for the first started `Session`,
    /// or [`SessionLateNotificationCount::ZERO`] before `StartSession`.
    #[inline]
    #[must_use]
    pub fn session_late_notification_count(&self) -> SessionLateNotificationCount {
        self.state
            .first_session
            .and_then(|sid| self.session_late_notification_count_for(sid))
            .unwrap_or(SessionLateNotificationCount::ZERO)
    }

    /// Return the bounded [`SessionLateNotificationCount`] recorded for `session`, or `None` if unknown.
    #[inline]
    #[must_use]
    pub fn session_late_notification_count_for(
        &self,
        session: SessionId,
    ) -> Option<SessionLateNotificationCount> {
        self.state.sessions.get(&session).map(|s| s.record.late_notification_count)
    }

    /// Return the bounded [`RetryEvidenceCount`] recorded in the current doubt of `job`,
    /// or `None` if unknown. Returns `0` when `job` is not `InDoubt`, and saturates at
    /// [`RetryEvidenceCount::MAX`] if a replayed log holds more.
    #[inline]
    #[must_use]
    pub fn retry_evidence_count(&self, job: JobId) -> Option<RetryEvidenceCount> {
        self.state.jobs.get(&job).map(|j| j.doubt.evidence_count())
    }

    /// Borrow the recorded [`RetrySafetyEvidence`] for `job` at `evidence_event`, if present.
    #[inline]
    #[must_use]
    pub fn retry_evidence(
        &self,
        job: JobId,
        evidence_event: EventId,
    ) -> Option<&'a RetrySafetyEvidence> {
        match self.state.log.get(evidence_event)?.payload() {
            Fact::RetryEvidenceRecorded { job: recorded, evidence, .. } if *recorded == job => {
                Some(evidence)
            }
            _ => None,
        }
    }

    /// Return the `EventId`s that recorded retry evidence in the current doubt of `job`,
    /// oldest first. Returns an empty slice when `job` is unknown or not `InDoubt`.
    ///
    /// Evidence recorded in an earlier doubt is excluded because it does not cover work
    /// performed after the `Job` reconciled back to `Running`.
    #[inline]
    #[must_use]
    pub fn current_retry_evidence(&self, job: JobId) -> &'a [EventId] {
        self.state.jobs.get(&job).map_or(&[], |j| j.doubt.evidence())
    }

    /// Borrow the underlying causal [`EventLog`].
    #[inline]
    #[must_use]
    pub const fn event_log(&self) -> &'a EventLog<Fact> {
        &self.state.log
    }

    /// Derive the child-scope [`CompositeEntryInput`] for a ready composite `Transition`
    /// by joining only its `PortKind::Dependency` input tokens in declared port order.
    ///
    /// `PortKind::Control` tokens contribute guard/synchronization matching only and
    /// are excluded from the joined `Context`.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::UnknownScope`], [`KernelError::ExpectedCompositeTransition`],
    /// [`KernelError::Petri`], [`KernelError::MissingContext`], or [`KernelError::Context`]
    /// when scope lookup, composite transition validation, token selection, or context
    /// resolution/join fails.
    pub fn derive_composite_entry_input<Item: Clone + Eq + ContextItemBytes>(
        &self,
        ready: &ReadyTransition,
        contexts: &ContextStore<Item>,
    ) -> Result<CompositeEntryInput<Item>, KernelError> {
        let scope_state = self.state.scope(ready.scope)?;
        let owner = scope_state.transition_owner(ready.transition);
        let (transition, _, consumed_pairs) = consume_enabled_inputs(
            scope_state.workflow_for(owner).net(),
            scope_state.marking_for(owner),
            ready.transition,
            &ready.selected_indices,
        )?;
        if transition.is_atomic() {
            return Err(KernelError::ExpectedCompositeTransition(ready.transition));
        }
        let context = self.state.join_dependency_contexts(&consumed_pairs, contexts)?;
        let outcome = derive_composite_entry_outcome(&consumed_pairs);
        Ok(CompositeEntryInput { context, outcome })
    }

    fn active_work_scopes(self) -> BTreeSet<ScopeInstanceId> {
        let mut active = BTreeSet::new();
        for job in self.state.jobs.values() {
            if job.record.phase().is_open() {
                let _ = active.insert(job.record.scope);
            }
        }
        for ready in self.ready_atomic_transitions() {
            let _ = active.insert(ready.scope);
        }
        for ready in self.ready_composite_entries() {
            let _ = active.insert(ready.scope);
        }
        for (scope, _) in self.ready_composite_exits() {
            let _ = active.insert(scope);
        }
        for (scope, _) in self.pending_expansions() {
            let _ = active.insert(scope);
        }
        for token in self.unmatched_guarded_tokens() {
            let _ = active.insert(token.scope);
        }
        let seeds: Vec<ScopeInstanceId> = active.iter().copied().collect();
        for scope_id in seeds {
            let mut cursor = scope_id;
            while let Some(parent_id) = self
                .state
                .scopes
                .get(&cursor)
                .and_then(|s| s.parent.as_ref())
                .map(|p| p.parent_scope)
            {
                let _ = active.insert(parent_id);
                cursor = parent_id;
            }
        }
        active
    }

    fn ready_transitions_by_kind(self, atomic: bool) -> Vec<ReadyTransition> {
        let mut ready = Vec::new();
        for (&scope_id, scope_state) in &self.state.scopes {
            collect_ready_transitions(
                scope_id,
                scope_state.active_revision,
                &scope_state.active_workflow,
                &scope_state.marking,
                &self.state.sessions,
                &self.state.context_to_session,
                atomic,
                &mut ready,
            );
            for cont in scope_state.continuations.values() {
                collect_ready_transitions(
                    scope_id,
                    scope_state.active_revision,
                    &cont.workflow,
                    &cont.marking,
                    &self.state.sessions,
                    &self.state.context_to_session,
                    atomic,
                    &mut ready,
                );
            }
        }
        ready
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper scans one marking with session registry and reverse context map"
)]
fn collect_ready_transitions(
    scope: ScopeInstanceId,
    revision: RevisionId,
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    marking: &Marking<KernelToken>,
    sessions: &BTreeMap<SessionId, SessionState>,
    context_to_session: &BTreeMap<ContextId, SessionId>,
    atomic: bool,
    out: &mut Vec<ReadyTransition>,
) {
    for transition in wf.net().transitions() {
        if transition.is_atomic() != atomic {
            continue;
        }
        for first_port in transition.inputs().iter().take(1) {
            let candidate_sessions: BTreeSet<SessionId> = marking
                .tokens_at(first_port.place())
                .iter()
                .filter_map(|token| context_to_session.get(token.data()).copied())
                .filter(|sid| sessions.get(sid).is_some_and(|s| s.record.status.is_active()))
                .collect();
            for session_id in candidate_sessions {
                if let Some(selected_indices) = find_matching_indices_for_session(
                    transition.inputs(),
                    marking,
                    context_to_session,
                    session_id,
                ) {
                    out.push(ReadyTransition {
                        session_id,
                        scope,
                        revision,
                        transition: transition.id(),
                        selected_indices,
                    });
                }
            }
        }
    }
}

fn collect_unmatched_guarded_tokens(
    scope: ScopeInstanceId,
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    marking: &Marking<KernelToken>,
    sessions: &BTreeMap<SessionId, SessionState>,
    context_to_session: &BTreeMap<ContextId, SessionId>,
    out: &mut Vec<UnmatchedDataToken>,
) {
    for (place, tokens) in marking.places() {
        if place == wf.exit() || wf.is_terminal(place) {
            continue;
        }
        let outgoing_ports: Vec<&InputPort<GuardTag>> = wf
            .net()
            .transitions()
            .iter()
            .flat_map(|tr| tr.inputs().iter().filter(|port| port.place() == place))
            .collect();
        // `WorkflowNet` guarantees every non-exit, non-terminal place can reach
        // `exit` or a terminal, so `outgoing_ports` is always non-empty here.
        if !outgoing_ports.iter().all(|port| port.guard().is_some()) {
            continue;
        }
        for (token_index, &token, session_id) in
            tokens.iter().enumerate().filter_map(|(idx, tok)| {
                context_to_session.get(tok.data()).copied().map(|sid| (idx, tok, sid))
            })
        {
            if !sessions.get(&session_id).is_some_and(|s| s.record.status.is_active()) {
                continue;
            }
            let matched = outgoing_ports
                .iter()
                .any(|port| port.guard().is_some_and(|g| token.matches_guard(g)));
            if !matched {
                out.push(UnmatchedDataToken { session_id, scope, place, token_index, token });
            }
        }
    }
}
