//! Internal state-machine records, transition effects, and lineage types for `ExecutionState`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use symbiote_context::{ContextId, ContextStore, ContextStoreWitness};
use symbiote_event_log::{CausalDepth, EventId};
use symbiote_petri::{
    ExitOutputFanout, GuardTag, IsolatedSplice, Marking, PlaceId, PortKind, SpliceError,
    SpliceReservation, SplicedWorkflowNet, TransitionId, WorkflowNet,
};

use super::WitnessedTransition;
use crate::domain::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, CoordinatorSteeringState,
    EpochMillis, INITIAL_REVISION_ID, JobId, JobLifecycle, KernelToken, LateNotificationCount,
    PendingSteeringGuidance, RevisionId, ScopeInstanceId, ScopeOutputState, SessionId,
    SessionLateNotificationCount, SessionRunSalt, SessionStatus, SteeringGuidance,
};
use crate::proofs::{ContinuationArena, ContinuationSlot, JobDoubt, should_advance_session_head};
use crate::protocol::{JobRecord, SessionRecord};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScopeWorkflowOwner {
    Active,
    Continuation(ContinuationSlot),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompositeParent {
    pub(super) session_id: SessionId,
    pub(super) parent_scope: ScopeInstanceId,
    pub(super) parent_continuation: ScopeWorkflowOwner,
    pub(super) parent_transition: TransitionId,
    pub(super) enter_event: EventId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ContinuationState {
    pub(super) workflow: WorkflowNet<CapabilityId, GuardTag>,
    pub(super) marking: Marking<KernelToken>,
    pub(super) target_owner: ScopeWorkflowOwner,
    pub(super) target_outputs: Vec<PlaceId>,
    pub(super) spliced_targets: BTreeSet<TransitionId>,
}

#[derive(Debug)]
pub(super) enum SplicePlan {
    Structural {
        owner: ScopeWorkflowOwner,
        target: TransitionId,
        spliced: SplicedWorkflowNet<CapabilityId, GuardTag>,
    },
    Isolated {
        owner: ScopeWorkflowOwner,
        isolated: IsolatedSplice<CapabilityId, GuardTag>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ScopeState {
    pub(super) session_id: Option<SessionId>,
    pub(super) parent: Option<CompositeParent>,
    pub(super) active_revision: RevisionId,
    pub(super) active_workflow: WorkflowNet<CapabilityId, GuardTag>,
    pub(super) marking: Marking<KernelToken>,
    pub(super) spliced_targets: BTreeSet<TransitionId>,
    pub(super) declared_outputs: BTreeMap<TransitionId, Vec<PlaceId>>,
    pub(super) continuation_transitions: BTreeMap<TransitionId, ContinuationSlot>,
    pub(super) continuations: ContinuationArena<ContinuationState>,
    pub(super) latest_structural_event: EventId,
    pub(super) structural_readers_at_current_revision: BTreeSet<EventId>,
    pub(super) output_state: ScopeOutputState,
}

impl ScopeState {
    pub(super) fn new(
        session_id: Option<SessionId>,
        parent: Option<CompositeParent>,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        marking: Marking<KernelToken>,
        start_event: EventId,
    ) -> Self {
        let mut declared_outputs = BTreeMap::new();
        for tr in workflow.net().transitions() {
            drop(declared_outputs.insert(tr.id(), tr.outputs().to_vec()));
        }
        Self {
            session_id,
            parent,
            active_revision: INITIAL_REVISION_ID,
            active_workflow: workflow,
            marking,
            spliced_targets: BTreeSet::new(),
            declared_outputs,
            continuation_transitions: BTreeMap::new(),
            continuations: ContinuationArena::new(),
            latest_structural_event: start_event,
            structural_readers_at_current_revision: BTreeSet::new(),
            output_state: ScopeOutputState::Pending,
        }
    }

    pub(super) fn transition_owner(&self, transition: TransitionId) -> ScopeWorkflowOwner {
        self.continuation_transitions
            .get(&transition)
            .copied()
            .map_or(ScopeWorkflowOwner::Active, ScopeWorkflowOwner::Continuation)
    }

    pub(super) fn workflow_for(
        &self,
        owner: ScopeWorkflowOwner,
    ) -> &WorkflowNet<CapabilityId, GuardTag> {
        match owner {
            ScopeWorkflowOwner::Active => &self.active_workflow,
            ScopeWorkflowOwner::Continuation(slot) => &self.continuations.get(slot).workflow,
        }
    }

    pub(super) fn marking_for(&self, owner: ScopeWorkflowOwner) -> &Marking<KernelToken> {
        match owner {
            ScopeWorkflowOwner::Active => &self.marking,
            ScopeWorkflowOwner::Continuation(slot) => &self.continuations.get(slot).marking,
        }
    }

    pub(super) fn set_marking_for(
        &mut self,
        owner: ScopeWorkflowOwner,
        next: Marking<KernelToken>,
    ) {
        match owner {
            ScopeWorkflowOwner::Active => self.marking = next,
            ScopeWorkflowOwner::Continuation(slot) => {
                self.continuations.get_mut(slot).marking = next;
            }
        }
    }

    pub(super) fn emit_tokens(
        &mut self,
        owner: ScopeWorkflowOwner,
        outputs: &[PlaceId],
        token: KernelToken,
    ) {
        for &place in outputs {
            self.emit_token_to_place(owner, place, token);
        }
    }

    pub(super) fn emit_token_to_place(
        &mut self,
        owner: ScopeWorkflowOwner,
        place: PlaceId,
        token: KernelToken,
    ) {
        let ScopeWorkflowOwner::Continuation(slot) = owner else {
            self.marking.push(place, token);
            return;
        };
        let cont = self.continuations.get_mut(slot);
        if place == cont.workflow.exit() {
            let next_owner = cont.target_owner;
            let targets = cont.target_outputs.clone();
            self.emit_tokens(next_owner, &targets, token);
        } else {
            cont.marking.push(place, token);
        }
    }

    pub(super) fn ancestor_terminal_targets(&self, owner: ScopeWorkflowOwner) -> Vec<PlaceId> {
        let mut terminals = Vec::new();
        let mut cursor = owner;
        while let ScopeWorkflowOwner::Continuation(slot) = cursor {
            let cont = self.continuations.get(slot);
            let parent_wf = self.workflow_for(cont.target_owner);
            for &out_place in &cont.target_outputs {
                if parent_wf.is_terminal(out_place) {
                    terminals.push(out_place);
                }
            }
            cursor = if cont.target_outputs.contains(&parent_wf.exit()) {
                cont.target_owner
            } else {
                ScopeWorkflowOwner::Active
            };
        }
        terminals
    }

    /// Every live net of this scope except the one `owner` names.
    pub(super) fn sibling_workflows(
        &self,
        owner: ScopeWorkflowOwner,
    ) -> impl Iterator<Item = &WorkflowNet<CapabilityId, GuardTag>> {
        core::iter::once((ScopeWorkflowOwner::Active, &self.active_workflow))
            .chain(
                self.continuations
                    .iter_slots()
                    .map(|(slot, cont)| (ScopeWorkflowOwner::Continuation(slot), &cont.workflow)),
            )
            .filter(move |&(candidate, _)| candidate != owner)
            .map(|(_, workflow)| workflow)
    }

    pub(super) fn ancestor_exit_fanout(&self, owner: ScopeWorkflowOwner) -> ExitOutputFanout {
        let ScopeWorkflowOwner::Continuation(slot) = owner else {
            return ExitOutputFanout::ONE;
        };
        let cont = self.continuations.get(slot);
        let parent_wf = self.workflow_for(cont.target_owner);
        let parent_exit_weight = self.ancestor_exit_fanout(cont.target_owner).as_usize();
        let total = cont.target_outputs.iter().fold(0usize, |acc, &out_place| {
            let weight = if out_place == parent_wf.exit() { parent_exit_weight } else { 1 };
            acc.saturating_add(weight)
        });
        ExitOutputFanout::saturating_from_usize(total)
    }

    pub(super) fn plan_splice(
        &self,
        target: TransitionId,
        child: &WorkflowNet<CapabilityId, GuardTag>,
    ) -> Result<SplicePlan, SpliceError> {
        let owner = self.transition_owner(target);
        let ancestor_terminals = self.ancestor_terminal_targets(owner);
        let exit_output_fanout = self.ancestor_exit_fanout(owner);
        let reservation = SpliceReservation::for_siblings(self.sibling_workflows(owner))
            .with_extra_terminal_targets(&ancestor_terminals)
            .with_exit_output_fanout(exit_output_fanout);
        let owner_wf = self.workflow_for(owner);
        let already_spliced = match owner {
            ScopeWorkflowOwner::Active => self.spliced_targets.contains(&target),
            ScopeWorkflowOwner::Continuation(slot) => {
                self.continuations.get(slot).spliced_targets.contains(&target)
            }
        };
        if already_spliced {
            let target_outputs = self.declared_outputs.get(&target).map_or(&[][..], Vec::as_slice);
            let isolated = owner_wf.splice_isolated_with_reservation(
                target,
                child,
                target_outputs,
                &reservation,
            )?;
            Ok(SplicePlan::Isolated { owner, isolated })
        } else {
            let spliced = owner_wf.splice_with_reservation(target, child, &reservation)?;
            Ok(SplicePlan::Structural { owner, target, spliced })
        }
    }
}

mod sorted_event_ids {
    use symbiote_event_log::EventId;

    /// Canonical, duplicate-free `EventId` list maintained in ascending `Ord` order.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(in crate::state) struct SortedEventIds(Vec<EventId>);

    impl SortedEventIds {
        pub(in crate::state) fn insert(&mut self, id: EventId) {
            if let Err(pos) = self.0.binary_search(&id) {
                self.0.insert(pos, id);
            }
        }

        pub(in crate::state) fn as_slice(&self) -> &[EventId] {
            &self.0
        }
    }
}

pub(super) use sorted_event_ids::SortedEventIds;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JobState {
    pub(super) record: JobRecord,
    pub(super) latest_event: EventId,
    pub(super) doubt: JobDoubt,
    pub(super) late_notifications: SortedEventIds,
    pub(super) late_notification_count: LateNotificationCount,
    pub(super) consumed_guidance: Vec<SteeringGuidance>,
}

impl JobState {
    /// Update `self.record.lifecycle` and keep `self.doubt` synchronized with the
    /// active lifecycle state on every transition.
    pub(super) fn enter_lifecycle(&mut self, lifecycle: JobLifecycle, event_id: EventId) {
        self.record.lifecycle = lifecycle;
        self.latest_event = event_id;
        self.doubt.enter_lifecycle(lifecycle);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionState {
    pub(super) record: SessionRecord,
    pub(super) head_depth: CausalDepth,
    pub(super) head_event: EventId,
    pub(super) active_gated_events: BTreeSet<EventId>,
    pub(super) all_session_events: BTreeSet<EventId>,
    pub(super) latest_context_update_event: Option<EventId>,
    pub(super) context_events_since_update: BTreeSet<EventId>,
    pub(super) latest_steering_event: Option<EventId>,
    pub(super) submissions_since_steering_event: BTreeSet<EventId>,
    pub(super) pending_guidance: PendingSteeringGuidance,
    pub(super) latest_guidance_event: Option<EventId>,
    pub(super) empty_guidance_submissions: BTreeSet<EventId>,
}

impl SessionState {
    pub(super) fn new(
        session_id: SessionId,
        initial_context_id: ContextId,
        run_salt: Option<SessionRunSalt>,
        start_event: EventId,
        start_depth: CausalDepth,
    ) -> Self {
        let mut active_gated_events = BTreeSet::new();
        let _ = active_gated_events.insert(start_event);
        let mut all_session_events = BTreeSet::new();
        let _ = all_session_events.insert(start_event);
        Self {
            record: SessionRecord {
                session_id,
                status: SessionStatus::Active,
                initial_context_id,
                head: initial_context_id,
                run_salt,
                start_event,
                steering_state: CoordinatorSteeringState::Running,
                late_notification_count: SessionLateNotificationCount::ZERO,
            },
            head_depth: start_depth,
            head_event: start_event,
            active_gated_events,
            all_session_events,
            latest_context_update_event: None,
            context_events_since_update: BTreeSet::new(),
            latest_steering_event: None,
            submissions_since_steering_event: BTreeSet::new(),
            pending_guidance: PendingSteeringGuidance::new(),
            latest_guidance_event: None,
            empty_guidance_submissions: BTreeSet::new(),
        }
    }

    pub(super) fn advance_head_if_newer(
        &mut self,
        event_id: EventId,
        causal_depth: CausalDepth,
        context_id: ContextId,
    ) {
        if should_advance_session_head(self.head_depth, self.head_event, causal_depth, event_id) {
            self.head_depth = causal_depth;
            self.head_event = event_id;
            self.record.head = context_id;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingExpansion {
    pub(super) session_id: SessionId,
    pub(super) scope: ScopeInstanceId,
    pub(super) transition: TransitionId,
    pub(super) outcome: GuardTag,
    pub(super) output_context_id: ContextId,
    pub(super) child_workflow: WorkflowNet<CapabilityId, GuardTag>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerifiedContribution {
    pub(super) event_id: EventId,
    pub(super) context_id: ContextId,
    pub(super) delta_start: usize,
    pub(super) delta_end: usize,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedContributionSet {
    pub(super) witness: ContextStoreWitness,
    pub(super) entries: Arc<[VerifiedContribution]>,
}

impl VerifiedContributionSet {
    pub(super) fn is_valid_for<Item>(&self, store: &ContextStore<Item>) -> bool {
        store.is_monotonic_extension_of(&self.witness)
    }
}

pub(super) type VerifiedContributions = VerifiedContributionSet;
pub(super) type ValidatedTransition = (WitnessedTransition, Option<VerifiedContributions>);

#[derive(Debug, Clone)]
pub(super) struct TokenLineage {
    pub(super) context_id: ContextId,
    pub(super) dep_origins: Vec<EventId>,
    pub(super) is_passthrough: bool,
    pub(super) verified_contributions: Option<VerifiedContributions>,
}

impl PartialEq for TokenLineage {
    fn eq(&self, other: &Self) -> bool {
        self.context_id == other.context_id
            && self.dep_origins == other.dep_origins
            && self.is_passthrough == other.is_passthrough
    }
}

impl Eq for TokenLineage {}

#[derive(Debug)]
pub(super) struct CreateJobEffect {
    pub(super) session_id: SessionId,
    pub(super) scope: ScopeInstanceId,
    pub(super) owner: ScopeWorkflowOwner,
    pub(super) revision: RevisionId,
    pub(super) job: JobId,
    pub(super) transition: TransitionId,
    pub(super) capability: CapabilityId,
    pub(super) next_marking: Marking<KernelToken>,
    pub(super) input_tokens: Vec<(PortKind, KernelToken)>,
}

#[derive(Debug)]
pub(super) struct EnterCompositeEffect {
    pub(super) session_id: SessionId,
    pub(super) parent_scope: ScopeInstanceId,
    pub(super) parent_continuation: ScopeWorkflowOwner,
    pub(super) child_scope: ScopeInstanceId,
    pub(super) transition: TransitionId,
    pub(super) next_parent_marking: Marking<KernelToken>,
    pub(super) child_workflow: WorkflowNet<CapabilityId, GuardTag>,
    pub(super) consumed_pairs: Vec<(PortKind, KernelToken)>,
    pub(super) entry_token: KernelToken,
}

#[derive(Debug)]
pub(super) struct ExitCompositeEffect {
    pub(super) session_id: SessionId,
    pub(super) parent_scope: ScopeInstanceId,
    pub(super) parent_continuation: ScopeWorkflowOwner,
    pub(super) child_scope: ScopeInstanceId,
    pub(super) parent_outputs: Vec<PlaceId>,
    pub(super) exit_place: PlaceId,
    pub(super) exit_token_index: usize,
    pub(super) exit_token_origin: EventId,
    pub(super) parent_output_token: KernelToken,
    pub(super) next_output_state: ScopeOutputState,
}

#[derive(Debug)]
pub(super) struct SucceedJobEffect {
    pub(super) session_id: SessionId,
    pub(super) job: JobId,
    pub(super) next_lifecycle: JobLifecycle,
    pub(super) scope: ScopeInstanceId,
    pub(super) owner: ScopeWorkflowOwner,
    pub(super) transition: TransitionId,
    pub(super) output_places: Vec<PlaceId>,
    pub(super) outcome: GuardTag,
    pub(super) output_context_id: ContextId,
    pub(super) proposed_expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
}

#[derive(Debug)]
pub(super) struct AdmitSpliceEffect {
    pub(super) session_id: SessionId,
    pub(super) scope: ScopeInstanceId,
    pub(super) source_result_event: EventId,
    pub(super) new_revision: RevisionId,
    pub(super) plan: SplicePlan,
    pub(super) forwarded_token: KernelToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GuidanceConsumptionSource {
    None,
    Session(SessionId),
    Global,
}

#[derive(Debug)]
pub(super) struct UpdatePhaseEffect {
    pub(super) session_id: SessionId,
    pub(super) job: JobId,
    pub(super) next_lifecycle: JobLifecycle,
    pub(super) deadline_epoch_ms: Option<EpochMillis>,
    pub(super) producer_descriptor_id: Option<ArtifactDigest>,
    pub(super) guidance_source: GuidanceConsumptionSource,
}

#[derive(Debug)]
pub(super) enum TransitionEffect {
    StartSession {
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        entry_token: KernelToken,
        run_salt: Option<SessionRunSalt>,
    },
    CompleteSession {
        session: SessionId,
    },
    CancelSession {
        session: SessionId,
    },
    UpdateSessionContext {
        session: SessionId,
        previous_head: ContextId,
        context_id: ContextId,
    },
    CreateJob(CreateJobEffect),
    EnterComposite(EnterCompositeEffect),
    RejectCompositeEntry {
        session_id: SessionId,
        parent_scope: ScopeInstanceId,
        parent_continuation: ScopeWorkflowOwner,
        transition: TransitionId,
        consumed_pairs: Vec<(PortKind, KernelToken)>,
        reason: CompositeEntryRejectionReason,
        next_parent_marking: Marking<KernelToken>,
    },
    ExitComposite(ExitCompositeEffect),
    UpdatePhase(UpdatePhaseEffect),
    RecordRetryEvidence {
        session_id: SessionId,
        job: JobId,
    },
    RetryJob {
        session_id: SessionId,
        superseded: JobId,
        replacement_record: JobRecord,
    },
    SucceedJob(SucceedJobEffect),
    RecordLateNotification {
        session_id: SessionId,
        job: JobId,
        next_count: LateNotificationCount,
        next_session_count: SessionLateNotificationCount,
    },
    AdmitSplice(AdmitSpliceEffect),
    RejectSplice {
        session_id: SessionId,
        scope: ScopeInstanceId,
        source_result_event: EventId,
    },
    SetSteeringState {
        session: Option<SessionId>,
        next_state: CoordinatorSteeringState,
    },
    QueueSteeringGuidance {
        session: Option<SessionId>,
        guidance: SteeringGuidance,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ValidationMode {
    Live,
    Replay,
}
