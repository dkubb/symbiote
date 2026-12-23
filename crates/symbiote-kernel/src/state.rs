//! Witnessed transition authority, replay-derived `ExecutionState`, and read-only `ExecutionView`.

use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use symbiote_context::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreWitness,
    EffectiveInput, MAX_CONTEXT_ITEMS, check_slices_byte_limit, common_prefix_len,
};
use symbiote_event_log::{
    Accepted, CausalDepth, EventCapacity, EventId, EventLog, Proposal, Refusal,
};
use symbiote_petri::{
    ExitOutputFanout, FireError, GuardTag, InputPort, IsolatedSplice, Marking, PetriNet, PlaceId,
    PortKind, SpliceError, SpliceReservation, SplicedWorkflowNet, Transition, TransitionBody,
    TransitionId, WorkflowNet,
};

use crate::domain::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, CoordinatorSteeringState,
    EpochMillis, ExpansionState, FailureKind, INITIAL_REVISION_ID, JobId, JobLifecycle, JobPhase,
    KernelToken, LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB,
    MAX_LATE_NOTIFICATIONS_PER_SESSION, MAX_PENDING_STEERING_GUIDANCE, MAX_RETRY_EVIDENCE_PER_JOB,
    PendingSteeringGuidance, ROOT_SCOPE_ID, RetryEvidenceCount, RetrySafetyEvidence, RevisionId,
    ScopeDrainState, ScopeInstanceId, ScopeOutputState, SessionId, SessionLateNotificationCount,
    SessionRunSalt, SpliceAdmissibility, SpliceRejectionReason, SteeringGuidance,
};
use crate::proofs::{
    ContinuationArena, ContinuationSlot, DEFAULT_COMPOSITE_ENTRY_OUTCOME, ExpansionAction,
    JobDoubt, LifecycleAction, ScopeAction, ScopeRole, SteeringAction, assign_place_ports_greedy,
    check_composite_entry_outcome, check_expansion_resolution, check_phase_transition,
    check_retry_evidence_allowed, check_revision_strictly_increasing, check_scope_action,
    check_session_late_notification_allowed, check_splice_admissibility,
    check_steering_guidance_queue_allowed, check_steering_transition, checked_provenance_join_len,
    dedup_contributions_in_port_order,
};
use crate::protocol::{
    Command, CompositeEntryInput, CreatedJobSummary, Fact, JobRecord, KernelError, ReadyTransition,
    ScopeRollup, UnmatchedDataToken,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeWorkflowOwner {
    Active,
    Continuation(ContinuationSlot),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompositeParent {
    parent_scope: ScopeInstanceId,
    parent_continuation: ScopeWorkflowOwner,
    parent_transition: TransitionId,
    enter_event: EventId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContinuationState {
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    marking: Marking<KernelToken>,
    target_owner: ScopeWorkflowOwner,
    target_outputs: Vec<PlaceId>,
    spliced_targets: BTreeSet<TransitionId>,
}

#[derive(Debug)]
enum SplicePlan {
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
struct ScopeState {
    parent: Option<CompositeParent>,
    active_revision: RevisionId,
    active_workflow: WorkflowNet<CapabilityId, GuardTag>,
    marking: Marking<KernelToken>,
    spliced_targets: BTreeSet<TransitionId>,
    declared_outputs: BTreeMap<TransitionId, Vec<PlaceId>>,
    continuation_transitions: BTreeMap<TransitionId, ContinuationSlot>,
    continuations: ContinuationArena<ContinuationState>,
    latest_structural_event: EventId,
    structural_readers_at_current_revision: BTreeSet<EventId>,
    output_state: ScopeOutputState,
}

impl ScopeState {
    fn new(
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

    fn transition_owner(&self, transition: TransitionId) -> ScopeWorkflowOwner {
        self.continuation_transitions
            .get(&transition)
            .copied()
            .map_or(ScopeWorkflowOwner::Active, ScopeWorkflowOwner::Continuation)
    }

    fn workflow_for(&self, owner: ScopeWorkflowOwner) -> &WorkflowNet<CapabilityId, GuardTag> {
        match owner {
            ScopeWorkflowOwner::Active => &self.active_workflow,
            ScopeWorkflowOwner::Continuation(slot) => &self.continuations.get(slot).workflow,
        }
    }

    fn marking_for(&self, owner: ScopeWorkflowOwner) -> &Marking<KernelToken> {
        match owner {
            ScopeWorkflowOwner::Active => &self.marking,
            ScopeWorkflowOwner::Continuation(slot) => &self.continuations.get(slot).marking,
        }
    }

    fn set_marking_for(&mut self, owner: ScopeWorkflowOwner, next: Marking<KernelToken>) {
        match owner {
            ScopeWorkflowOwner::Active => self.marking = next,
            ScopeWorkflowOwner::Continuation(slot) => {
                self.continuations.get_mut(slot).marking = next;
            }
        }
    }

    fn emit_tokens(&mut self, owner: ScopeWorkflowOwner, outputs: &[PlaceId], token: KernelToken) {
        for &place in outputs {
            self.emit_token_to_place(owner, place, token);
        }
    }

    fn emit_token_to_place(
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

    fn ancestor_terminal_targets(&self, owner: ScopeWorkflowOwner) -> Vec<PlaceId> {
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
    fn sibling_workflows(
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

    fn ancestor_exit_fanout(&self, owner: ScopeWorkflowOwner) -> ExitOutputFanout {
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

    fn plan_splice(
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
    pub(super) struct SortedEventIds(Vec<EventId>);

    impl SortedEventIds {
        pub(super) fn insert(&mut self, id: EventId) {
            if let Err(pos) = self.0.binary_search(&id) {
                self.0.insert(pos, id);
            }
        }

        pub(super) fn as_slice(&self) -> &[EventId] {
            &self.0
        }
    }
}

use sorted_event_ids::SortedEventIds;

#[derive(Debug, Clone, PartialEq, Eq)]
struct JobState {
    record: JobRecord,
    latest_event: EventId,
    doubt: JobDoubt,
    late_notifications: SortedEventIds,
    late_notification_count: LateNotificationCount,
    consumed_guidance: Vec<SteeringGuidance>,
}

impl JobState {
    /// Update `self.record.lifecycle` and keep `self.doubt` synchronized with the
    /// active lifecycle state on every transition.
    fn enter_lifecycle(&mut self, lifecycle: JobLifecycle, event_id: EventId) {
        self.record.lifecycle = lifecycle;
        self.latest_event = event_id;
        self.doubt.enter_lifecycle(lifecycle);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingExpansion {
    scope: ScopeInstanceId,
    transition: TransitionId,
    outcome: GuardTag,
    output_context_id: ContextId,
    child_workflow: WorkflowNet<CapabilityId, GuardTag>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedContribution {
    event_id: EventId,
    context_id: ContextId,
    delta_start: usize,
    delta_end: usize,
}

#[derive(Debug, Clone)]
struct VerifiedContributionSet {
    witness: ContextStoreWitness,
    entries: Arc<[VerifiedContribution]>,
}

impl VerifiedContributionSet {
    fn is_valid_for<Item>(&self, store: &ContextStore<Item>) -> bool {
        store.is_monotonic_extension_of(&self.witness)
    }
}

type VerifiedContributions = VerifiedContributionSet;
type ValidatedTransition = (WitnessedTransition, Option<VerifiedContributions>);

#[derive(Debug, Clone)]
struct TokenLineage {
    context_id: ContextId,
    dep_origins: Vec<EventId>,
    is_passthrough: bool,
    verified_contributions: Option<VerifiedContributions>,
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
struct CreateJobEffect {
    scope: ScopeInstanceId,
    owner: ScopeWorkflowOwner,
    revision: RevisionId,
    job: JobId,
    transition: TransitionId,
    capability: CapabilityId,
    next_marking: Marking<KernelToken>,
    input_tokens: Vec<(PortKind, KernelToken)>,
}

#[derive(Debug)]
struct EnterCompositeEffect {
    parent_scope: ScopeInstanceId,
    parent_continuation: ScopeWorkflowOwner,
    child_scope: ScopeInstanceId,
    transition: TransitionId,
    next_parent_marking: Marking<KernelToken>,
    child_workflow: WorkflowNet<CapabilityId, GuardTag>,
    consumed_pairs: Vec<(PortKind, KernelToken)>,
    entry_token: KernelToken,
}

#[derive(Debug)]
struct ExitCompositeEffect {
    parent_scope: ScopeInstanceId,
    parent_continuation: ScopeWorkflowOwner,
    child_scope: ScopeInstanceId,
    parent_outputs: Vec<PlaceId>,
    exit_place: PlaceId,
    exit_token_index: usize,
    exit_token_origin: EventId,
    parent_output_token: KernelToken,
    next_output_state: ScopeOutputState,
}

#[derive(Debug)]
struct SucceedJobEffect {
    job: JobId,
    next_lifecycle: JobLifecycle,
    scope: ScopeInstanceId,
    owner: ScopeWorkflowOwner,
    transition: TransitionId,
    output_places: Vec<PlaceId>,
    outcome: GuardTag,
    output_context_id: ContextId,
    proposed_expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
}

#[derive(Debug)]
struct AdmitSpliceEffect {
    scope: ScopeInstanceId,
    source_result_event: EventId,
    new_revision: RevisionId,
    plan: SplicePlan,
    forwarded_token: KernelToken,
}

#[derive(Debug)]
struct UpdatePhaseEffect {
    job: JobId,
    next_lifecycle: JobLifecycle,
    deadline_epoch_ms: Option<EpochMillis>,
    producer_descriptor_id: Option<ArtifactDigest>,
    consumes_pending_guidance: bool,
}

#[derive(Debug)]
enum TransitionEffect {
    StartSession {
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        entry_token: KernelToken,
        run_salt: Option<SessionRunSalt>,
    },
    CreateJob(CreateJobEffect),
    EnterComposite(EnterCompositeEffect),
    RejectCompositeEntry {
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
        job: JobId,
    },
    RetryJob {
        superseded: JobId,
        replacement_record: JobRecord,
    },
    SucceedJob(SucceedJobEffect),
    RecordLateNotification {
        job: JobId,
        next_count: LateNotificationCount,
        next_session_count: SessionLateNotificationCount,
    },
    AdmitSplice(AdmitSpliceEffect),
    RejectSplice {
        scope: ScopeInstanceId,
        source_result_event: EventId,
    },
    SetSteeringState {
        next_state: CoordinatorSteeringState,
    },
    QueueSteeringGuidance {
        guidance: SteeringGuidance,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidationMode {
    Live,
    Replay,
}

/// Move-once internal domain-checked transition witness minted by [`ExecutionState::validate_command`].
///
/// External callers cannot construct or observe this type; it carries only the
/// kernel domain validation result before `EventLog` freshness, capacity, and
/// causal admission run inside [`ExecutionState::apply_with_persist`].
#[derive(Debug)]
pub(crate) struct WitnessedTransition {
    event_id: EventId,
    fact: Fact,
    effect: TransitionEffect,
}

impl WitnessedTransition {
    /// Return the proposed [`EventId`] carried by this witness.
    #[inline]
    #[must_use]
    pub(crate) const fn event_id(&self) -> EventId {
        self.event_id
    }

    /// Borrow the minimal [`Fact`] that will be admitted to the `EventLog`.
    #[inline]
    #[must_use]
    pub(crate) const fn fact(&self) -> &Fact {
        &self.fact
    }
}

/// Pure, replay-derived execution authority for one Symbiote `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionState {
    log: EventLog<Fact>,
    session: Option<SessionId>,
    session_start_event: Option<EventId>,
    run_salt: Option<SessionRunSalt>,
    highest_revision: RevisionId,
    latest_revision_event: Option<EventId>,
    scopes: BTreeMap<ScopeInstanceId, ScopeState>,
    jobs: BTreeMap<JobId, JobState>,
    session_late_notification_count: SessionLateNotificationCount,
    pending_expansions: BTreeMap<EventId, PendingExpansion>,
    token_lineage: BTreeMap<EventId, TokenLineage>,
    steering_state: CoordinatorSteeringState,
    latest_steering_event: Option<EventId>,
    submissions_since_steering_event: BTreeSet<EventId>,
    pending_guidance: PendingSteeringGuidance,
    latest_guidance_event: Option<EventId>,
    empty_guidance_submissions: BTreeSet<EventId>,
}

impl Default for ExecutionState {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionState {
    /// Create an empty `ExecutionState` awaiting [`Command::StartSession`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            log: EventLog::new(),
            session: None,
            session_start_event: None,
            run_salt: None,
            highest_revision: INITIAL_REVISION_ID,
            latest_revision_event: None,
            scopes: BTreeMap::new(),
            jobs: BTreeMap::new(),
            session_late_notification_count: SessionLateNotificationCount::ZERO,
            pending_expansions: BTreeMap::new(),
            token_lineage: BTreeMap::new(),
            steering_state: CoordinatorSteeringState::Running,
            latest_steering_event: None,
            submissions_since_steering_event: BTreeSet::new(),
            pending_guidance: PendingSteeringGuidance::new(),
            latest_guidance_event: None,
            empty_guidance_submissions: BTreeSet::new(),
        }
    }

    /// Create an empty `ExecutionState` with an explicit `EventLog` [`EventCapacity`].
    #[must_use]
    pub const fn with_max_events(max_events: EventCapacity) -> Self {
        Self {
            log: EventLog::with_max_events(max_events),
            session: None,
            session_start_event: None,
            run_salt: None,
            highest_revision: INITIAL_REVISION_ID,
            latest_revision_event: None,
            scopes: BTreeMap::new(),
            jobs: BTreeMap::new(),
            session_late_notification_count: SessionLateNotificationCount::ZERO,
            pending_expansions: BTreeMap::new(),
            token_lineage: BTreeMap::new(),
            steering_state: CoordinatorSteeringState::Running,
            latest_steering_event: None,
            submissions_since_steering_event: BTreeSet::new(),
            pending_guidance: PendingSteeringGuidance::new(),
            latest_guidance_event: None,
            empty_guidance_submissions: BTreeSet::new(),
        }
    }

    /// Return a read-only [`ExecutionView`] over this `ExecutionState`.
    #[inline]
    #[must_use]
    pub const fn view(&self) -> ExecutionView<'_> {
        ExecutionView { state: self }
    }

    /// Borrow the underlying causal [`EventLog`].
    #[inline]
    #[must_use]
    pub const fn event_log(&self) -> &EventLog<Fact> {
        &self.log
    }

    /// Validate an untrusted [`Command`] into an internal move-once `WitnessedTransition`,
    /// admit its [`Fact`] into the [`EventLog`], and apply its effect.
    ///
    /// Diagnostic metadata on `proposal` is stripped by `EventLog::admit`.
    /// Any refusal leaves semantic state unchanged and permanently consumes a
    /// fresh proposed [`EventId`].
    ///
    /// # Errors
    ///
    /// Returns [`Refusal`] when `proposal.id` is repeated, causal admission
    /// fails, capacity is exhausted, or kernel domain validation rejects the
    /// command.
    pub fn apply<Diag>(
        &mut self,
        proposal: Proposal<Command, Diag>,
    ) -> Result<Accepted<Fact>, Refusal<KernelError>> {
        let Ok(outcome) =
            self.apply_with_persist(proposal, |_| Ok::<(), core::convert::Infallible>(()));
        outcome
    }

    /// Validate an untrusted [`Command`] into an internal move-once `WitnessedTransition`,
    /// invoke `persist` with the sealed [`Accepted`] [`Fact`] or fresh
    /// `(EventId, &Refusal)` before mutating state, and apply the effect or
    /// refusal only when `persist` returns `Ok(())`.
    ///
    /// Non-mutating repeat refusals ([`Refusal::RepeatedAcceptedId`] and
    /// [`Refusal::RepeatedRejectedId`]) return `Ok(Err(refusal))` without
    /// invoking `persist`. Diagnostic metadata on `proposal` is stripped before
    /// minting an [`Accepted`] [`Fact`]. If `persist` returns `Err(err)`, this
    /// [`ExecutionState`] remains unchanged.
    ///
    /// # Errors
    ///
    /// Returns `Err(err)` when `persist` fails.
    /// Returns `Ok(Err(refusal))` when causal admission or kernel validation
    /// rejects the proposal and `persist` succeeds (or is skipped for a repeat
    /// refusal).
    pub fn apply_with_persist<Diag, PErr>(
        &mut self,
        proposal: Proposal<Command, Diag>,
        persist: impl FnOnce(
            Result<&Accepted<Fact>, (EventId, &Refusal<KernelError>)>,
        ) -> Result<(), PErr>,
    ) -> Result<Result<Accepted<Fact>, Refusal<KernelError>>, PErr> {
        let (event_id, command, _diagnostic) = proposal.into_parts();
        if let Some(refusal) = self.check_repeat_event_id(event_id) {
            return Ok(Err(refusal));
        }
        let validated = self.validate_command(event_id, command).map(|witnessed| (witnessed, None));
        self.apply_validated_with_persist(event_id, validated, persist)
    }

    /// Validate an untrusted [`Command`] against both kernel invariants and `contexts`,
    /// admit its [`Fact`] into the [`EventLog`], and apply its effect.
    ///
    /// Compared with [`Self::apply`], this method additionally verifies every
    /// `ContextId` introduced or joined by the command against `contexts`,
    /// including 0-port, single-port, and multi-port `Command::EnterComposite`
    /// entry contexts, `Command::RejectCompositeEntry` overflow claims, and
    /// monotonic append-only `Command::ReportSuccess` output contexts.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal`] when `proposal.id` is repeated, causal admission
    /// fails, capacity is exhausted, kernel domain validation rejects the
    /// command, or `contexts` validation fails.
    pub fn apply_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes, Diag>(
        &mut self,
        proposal: Proposal<Command, Diag>,
        contexts: &ContextStore<Item>,
    ) -> Result<Accepted<Fact>, Refusal<KernelError>> {
        let Ok(outcome) = self.apply_with_contexts_and_persist(proposal, contexts, |_| {
            Ok::<(), core::convert::Infallible>(())
        });
        outcome
    }

    /// Validate an untrusted [`Command`] against both kernel invariants and `contexts`,
    /// invoke `persist` with the sealed [`Accepted`] [`Fact`] or fresh
    /// `(EventId, &Refusal)` before mutating state, and apply the effect or
    /// refusal only when `persist` returns `Ok(())`.
    ///
    /// Non-mutating repeat refusals ([`Refusal::RepeatedAcceptedId`] and
    /// [`Refusal::RepeatedRejectedId`]) return `Ok(Err(refusal))` without
    /// invoking `persist`. If `persist` returns `Err(err)`, this
    /// [`ExecutionState`] remains unchanged.
    ///
    /// # Errors
    ///
    /// Returns `Err(err)` when `persist` fails.
    /// Returns `Ok(Err(refusal))` when causal admission, kernel validation, or
    /// `contexts` verification rejects the proposal and `persist` succeeds (or
    /// is skipped for a repeat refusal).
    pub fn apply_with_contexts_and_persist<
        Item: Clone + Eq + Hash + ContextItemBytes,
        Diag,
        PErr,
    >(
        &mut self,
        proposal: Proposal<Command, Diag>,
        contexts: &ContextStore<Item>,
        persist: impl FnOnce(
            Result<&Accepted<Fact>, (EventId, &Refusal<KernelError>)>,
        ) -> Result<(), PErr>,
    ) -> Result<Result<Accepted<Fact>, Refusal<KernelError>>, PErr> {
        let (event_id, command, _diagnostic) = proposal.into_parts();
        if let Some(refusal) = self.check_repeat_event_id(event_id) {
            return Ok(Err(refusal));
        }
        let validated = self.validate_with_contexts(event_id, command, contexts);
        self.apply_validated_with_persist(event_id, validated, persist)
    }

    /// Return why `command` would be refused as `event_id`, or `None` when it is valid.
    ///
    /// Performs the same kernel and `contexts` validation as
    /// [`Self::apply_with_contexts_and_persist`] without mutating state.
    /// `EventLog` checks (whether `event_id` is fresh and causally ordered and
    /// whether the log has capacity) are intentionally excluded.
    #[must_use]
    pub fn refusal_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        &self,
        event_id: EventId,
        command: Command,
        contexts: &ContextStore<Item>,
    ) -> Option<KernelError> {
        self.validate_with_contexts(event_id, command, contexts).err()
    }

    fn validate_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        &self,
        event_id: EventId,
        command: Command,
        contexts: &ContextStore<Item>,
    ) -> Result<ValidatedTransition, KernelError> {
        let witnessed = self.validate_command(event_id, command)?;
        let verified_contributions = self.verify_witnessed_contexts(&witnessed, contexts)?;
        Ok((witnessed, verified_contributions))
    }

    fn check_repeat_event_id(&self, event_id: EventId) -> Option<Refusal<KernelError>> {
        if self.log.contains_accepted(event_id) {
            return Some(Refusal::RepeatedAcceptedId(event_id));
        }
        if self.log.contains_rejected(event_id) {
            return Some(Refusal::RepeatedRejectedId(event_id));
        }
        None
    }

    fn apply_validated_with_persist<PErr>(
        &mut self,
        event_id: EventId,
        validated: Result<ValidatedTransition, KernelError>,
        persist: impl FnOnce(
            Result<&Accepted<Fact>, (EventId, &Refusal<KernelError>)>,
        ) -> Result<(), PErr>,
    ) -> Result<Result<Accepted<Fact>, Refusal<KernelError>>, PErr> {
        let (witnessed, verified_contributions) = match validated {
            Ok(pair) => pair,
            Err(err) => {
                let Ok(slot) = self.log.try_reserve_rejected(event_id) else {
                    return Ok(Err(Refusal::CapacityExceeded));
                };
                let refusal = Refusal::DomainRejected(err);
                persist(Err((event_id, &refusal)))?;
                slot.commit();
                return Ok(Err(refusal));
            }
        };

        let fact_proposal = Proposal::new(event_id, witnessed.fact().clone());
        match self.log.admit_with_persist(fact_proposal, |_, _| Ok(()), persist)? {
            Ok(accepted) => {
                self.apply_witnessed(witnessed, accepted.depth(), verified_contributions);
                Ok(Ok(accepted))
            }
            Err(refusal) => Ok(Err(refusal)),
        }
    }

    /// Reconstruct an entire [`ExecutionState`] purely from accepted [`Fact`]s
    /// using [`EventCapacity::MAX`] as the `EventLog` event limit.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// causal `EventLog` admission, or recorded `CausalDepth`.
    pub fn replay(events: &[Accepted<Fact>]) -> Result<Self, KernelError> {
        Self::replay_with_max_events(events, EventCapacity::MAX)
    }

    /// Reconstruct an entire [`ExecutionState`] purely from accepted [`Fact`]s
    /// with an explicit `EventLog` [`EventCapacity`].
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// causal `EventLog` admission, `max_events` capacity, or recorded `CausalDepth`.
    pub fn replay_with_max_events(
        events: &[Accepted<Fact>],
        max_events: EventCapacity,
    ) -> Result<Self, KernelError> {
        let mut state = Self::with_max_events(max_events);
        for event in events {
            let event_id = event.id();
            let command = state.command_from_fact(event_id, event.payload())?;
            let witnessed =
                state.validate_command_with_mode(event_id, command, ValidationMode::Replay)?;
            state.replay_step(event, witnessed, None)?;
        }
        Ok(state)
    }

    /// Reconstruct an entire [`ExecutionState`] from accepted [`Fact`]s while
    /// verifying every `ContextId` against `contexts`, using [`EventCapacity::MAX`].
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// `contexts` verification (including 0-port and multi-port composite
    /// entries), causal `EventLog` admission, or recorded `CausalDepth`.
    pub fn replay_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
        events: &[Accepted<Fact>],
        contexts: &ContextStore<Item>,
    ) -> Result<Self, KernelError> {
        Self::replay_with_contexts_and_max_events(events, contexts, EventCapacity::MAX)
    }

    /// Reconstruct an entire [`ExecutionState`] from accepted [`Fact`]s while
    /// verifying every `ContextId` against `contexts`, with an explicit
    /// `EventLog` [`EventCapacity`].
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// `contexts` verification, causal `EventLog` admission, `max_events`
    /// capacity, or recorded `CausalDepth`.
    pub fn replay_with_contexts_and_max_events<Item: Clone + Eq + Hash + ContextItemBytes>(
        events: &[Accepted<Fact>],
        contexts: &ContextStore<Item>,
        max_events: EventCapacity,
    ) -> Result<Self, KernelError> {
        let mut state = Self::with_max_events(max_events);
        for event in events {
            let event_id = event.id();
            let command = state.command_from_fact(event_id, event.payload())?;
            let witnessed =
                state.validate_command_with_mode(event_id, command, ValidationMode::Replay)?;
            let verified_contributions = state.verify_witnessed_contexts(&witnessed, contexts)?;
            state.replay_step(event, witnessed, verified_contributions)?;
        }
        Ok(state)
    }

    fn replay_step(
        &mut self,
        event: &Accepted<Fact>,
        witnessed: WitnessedTransition,
        verified_contributions: Option<VerifiedContributions>,
    ) -> Result<(), KernelError> {
        let event_id = event.id();
        let fact = event.payload();
        if *witnessed.fact() != *fact {
            return Err(KernelError::ReplayLogMismatch(event_id));
        }
        let restored = self
            .log
            .restore_accepted(event_id, fact.clone())
            .map_err(|_| KernelError::ReplayLogMismatch(event_id))?;
        if restored != *event {
            return Err(KernelError::ReplayLogMismatch(event_id));
        }
        self.apply_witnessed(witnessed, restored.depth(), verified_contributions);
        Ok(())
    }

    /// Permanently record a rejected [`EventId`] during durable recovery.
    ///
    /// Recording an already rejected [`EventId`] is idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::EventIdConflict`] when `id` already exists in the
    /// accepted history of the [`EventLog`], or
    /// [`KernelError::EventLogCapacityExceeded`] when the rejected-ID cap is reached.
    pub fn restore_rejected(&mut self, id: EventId) -> Result<(), KernelError> {
        self.log.record_rejected(id).map_err(|refusal| match refusal {
            Refusal::CapacityExceeded => KernelError::EventLogCapacityExceeded,
            _ => KernelError::EventIdConflict(id),
        })
    }

    /// Derive the structural value-equality [`EffectiveInput`] for `job` by joining only
    /// its `PortKind::Dependency` input tokens in declared port order.
    ///
    /// `PortKind::Control` tokens, runtime `JobId`, and event timing are excluded.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::UnknownJob`], [`KernelError::MissingContext`], or
    /// [`KernelError::Context`] when context resolution or join bounds fail.
    pub fn derive_effective_input<Item: Clone + Eq + ContextItemBytes>(
        &self,
        job: JobId,
        store: &ContextStore<Item>,
    ) -> Result<EffectiveInput<CapabilityId, Item>, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let context = self.join_dependency_contexts(&job_state.record.input_tokens, store)?;
        Ok(EffectiveInput::new(job_state.record.capability, context))
    }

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

    fn validate_command_with_mode(
        &self,
        event_id: EventId,
        command: Command,
        mode: ValidationMode,
    ) -> Result<WitnessedTransition, KernelError> {
        match command {
            Command::StartSession {
                session,
                workflow,
                initial_context_id,
                entry_outcome,
                run_salt,
            } => self.validate_start_session(
                event_id,
                session,
                workflow,
                initial_context_id,
                entry_outcome,
                run_salt,
            ),
            _ if self.session.is_none() => Err(KernelError::SessionNotStarted),
            Command::CreateJob { scope, job, transition, selected_indices } => {
                self.validate_create_job(event_id, scope, job, transition, &selected_indices)
            }
            Command::EnterComposite {
                parent_scope,
                child_scope,
                transition,
                selected_indices,
                entry_context_id,
            } => self.validate_enter_composite(
                event_id,
                parent_scope,
                child_scope,
                transition,
                &selected_indices,
                entry_context_id,
            ),
            Command::RejectCompositeEntry {
                parent_scope,
                transition,
                selected_indices,
                reason,
            } => self.validate_reject_composite_entry(
                event_id,
                parent_scope,
                transition,
                &selected_indices,
                reason,
            ),
            Command::ExitComposite { child_scope, exit_token_index } => {
                self.validate_exit_composite(event_id, child_scope, exit_token_index)
            }
            Command::SubmitJob { job, deadline_epoch_ms, producer_descriptor_id } => {
                self.validate_submit_job(event_id, job, deadline_epoch_ms, producer_descriptor_id)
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
            Command::ReportSuccess { job, outcome, output_context_id, proposed_expansion } => self
                .validate_report_success(
                    event_id,
                    job,
                    outcome,
                    output_context_id,
                    proposed_expansion,
                ),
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
                self.validate_steering_transition(event_id, SteeringAction::Pause)
            }
            Command::ResumeAdmissions => {
                self.validate_steering_transition(event_id, SteeringAction::Resume)
            }
            Command::QueueSteeringGuidance { guidance } => {
                self.validate_queue_steering_guidance(event_id, guidance)
            }
        }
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
        if self.session.is_some() {
            return Err(KernelError::SessionAlreadyStarted);
        }
        let entry_token = KernelToken::new(event_id, initial_context_id, entry_outcome);
        let fact = Fact::SessionStarted {
            session,
            workflow: workflow.clone(),
            initial_context_id,
            entry_outcome,
            run_salt,
            causes: Vec::new(),
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::StartSession { session, workflow, entry_token, run_salt },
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
        if let Some(expected) = single_dependency_context_id(&consumed_pairs)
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
        if reason == CompositeEntryRejectionReason::ContextLimitExceeded
            && !has_distinct_dependency_contexts(&consumed_pairs)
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
        let Some(outcome) =
            check_phase_transition(job_state.record.lifecycle, false, LifecycleAction::Submit)
        else {
            return Err(KernelError::InvalidPhaseTransition {
                job,
                phase: job_state.record.phase(),
            });
        };
        let consumed_guidance_count = self.pending_guidance.consumed_count();
        let mut raw_causes = vec![job_state.latest_event];
        raw_causes.extend(self.latest_steering_event);
        raw_causes.extend(self.latest_guidance_event);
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
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms,
                producer_descriptor_id,
                consumes_pending_guidance: consumed_guidance_count.is_some(),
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
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumes_pending_guidance: false,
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
            effect: TransitionEffect::RecordRetryEvidence { job },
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
            effect: TransitionEffect::RetryJob { superseded, replacement_record },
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
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumes_pending_guidance: false,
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
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumes_pending_guidance: false,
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
        let fact = Fact::JobSucceeded {
            job,
            outcome,
            output_context_id,
            proposed_expansion: proposed_expansion.clone(),
            causes: vec![job_state.latest_event],
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::SucceedJob(SucceedJobEffect {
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
                job,
                next_lifecycle: outcome.next_lifecycle,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumes_pending_guidance: false,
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
        let phase = job_state.record.phase();
        let (next_count, next_session_count) = match mode {
            ValidationMode::Live => {
                let Some(pair) = check_session_late_notification_allowed(
                    phase,
                    job_state.late_notification_count,
                    self.session_late_notification_count,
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
                let next_session_count = self
                    .session_late_notification_count
                    .increment()
                    .unwrap_or(SessionLateNotificationCount::MAX);
                (next_count, next_session_count)
            }
        };
        let fact =
            Fact::LateNotificationRecorded { job, detail, causes: vec![job_state.latest_event] };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RecordLateNotification {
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
            effect: TransitionEffect::RejectSplice { scope, source_result_event },
        })
    }

    fn validate_steering_transition(
        &self,
        event_id: EventId,
        action: SteeringAction,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(next_state) = check_steering_transition(self.steering_state, action) else {
            let target = match action {
                SteeringAction::Pause => CoordinatorSteeringState::Paused,
                SteeringAction::Resume => CoordinatorSteeringState::Running,
            };
            return Err(KernelError::InvalidSteeringTransition {
                current: self.steering_state,
                target,
            });
        };
        let mut raw_causes = Vec::new();
        raw_causes.extend(self.latest_steering_event.or(self.session_start_event));
        if action == SteeringAction::Pause {
            raw_causes.extend(self.submissions_since_steering_event.iter().copied());
        }
        let causes = dedup_causes(&raw_causes);
        let fact = match action {
            SteeringAction::Pause => Fact::AdmissionsPaused { causes },
            SteeringAction::Resume => Fact::AdmissionsResumed { causes },
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::SetSteeringState { next_state },
        })
    }

    fn validate_queue_steering_guidance(
        &self,
        event_id: EventId,
        guidance: SteeringGuidance,
    ) -> Result<WitnessedTransition, KernelError> {
        if !check_steering_guidance_queue_allowed(self.pending_guidance.len()) {
            return Err(KernelError::SteeringGuidanceQueueFull {
                max: MAX_PENDING_STEERING_GUIDANCE,
            });
        }
        let mut raw_causes = Vec::new();
        raw_causes.extend(self.latest_guidance_event.or(self.session_start_event));
        raw_causes.extend(self.empty_guidance_submissions.iter().copied());
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::SteeringGuidanceQueued { guidance: guidance.clone(), causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::QueueSteeringGuidance { guidance },
        })
    }

    fn scope(&self, scope: ScopeInstanceId) -> Result<&ScopeState, KernelError> {
        self.scopes.get(&scope).ok_or(KernelError::UnknownScope(scope))
    }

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

    fn command_from_fact(&self, event_id: EventId, fact: &Fact) -> Result<Command, KernelError> {
        match fact {
            Fact::SessionStarted {
                session,
                workflow,
                initial_context_id,
                entry_outcome,
                run_salt,
                ..
            } => Ok(Self::start_session_command(
                *session,
                workflow,
                *initial_context_id,
                *entry_outcome,
                *run_salt,
            )),
            Fact::JobCreated { scope, job, transition, input_tokens, .. } => {
                self.job_created_command(event_id, *scope, *job, *transition, input_tokens)
            }
            Fact::CompositeEntered {
                parent_scope,
                child_scope,
                transition,
                consumed_tokens,
                entry_context_id,
                ..
            } => self.composite_entered_command(
                event_id,
                *parent_scope,
                *child_scope,
                *transition,
                consumed_tokens,
                *entry_context_id,
            ),
            Fact::CompositeEntryRejected {
                parent_scope,
                transition,
                consumed_tokens,
                reason,
                ..
            } => self.composite_entry_rejected_command(
                event_id,
                *parent_scope,
                *transition,
                consumed_tokens,
                *reason,
            ),
            Fact::CompositeExited { child_scope, exit_token, .. } => {
                self.composite_exited_command(event_id, *child_scope, *exit_token)
            }
            Fact::JobSubmitted { job, deadline_epoch_ms, producer_descriptor_id, .. } => {
                Ok(Self::job_submitted_command(
                    *job,
                    *deadline_epoch_ms,
                    producer_descriptor_id.as_ref(),
                ))
            }
            Fact::JobRunning { job, .. } => self.job_running_command(*job),
            Fact::JobInDoubt { job, .. } => Ok(Command::MarkInDoubt { job: *job }),
            Fact::RetryEvidenceRecorded { job, evidence, .. } => {
                Ok(Command::RecordRetryEvidence { job: *job, evidence: *evidence })
            }
            Fact::JobRetried { superseded, replacement, evidence_event, .. } => {
                Ok(Self::job_retried_command(*superseded, *replacement, *evidence_event))
            }
            Fact::CancelRequested { job, .. } => Ok(Command::RequestCancel { job: *job }),
            Fact::CancelAcknowledged { job, causes } => {
                Self::cancel_acknowledged_command(event_id, *job, causes)
            }
            Fact::JobSucceeded { job, outcome, output_context_id, proposed_expansion, .. } => {
                Ok(Self::job_succeeded_command(
                    *job,
                    *outcome,
                    *output_context_id,
                    proposed_expansion.as_ref(),
                ))
            }
            Fact::JobFailed { job, reason, .. } => {
                Ok(Command::ReportFailure { job: *job, reason: *reason })
            }
            Fact::JobCancelled { job, .. } => {
                Ok(Command::ReportFailure { job: *job, reason: FailureKind::Cancelled })
            }
            Fact::LateNotificationRecorded { job, detail, .. } => {
                Ok(Command::RecordLateNotification { job: *job, detail: detail.clone() })
            }
            Fact::SpliceAdmitted { scope, source_result_event, new_revision, .. } => {
                Ok(Self::splice_admitted_command(*scope, *source_result_event, *new_revision))
            }
            Fact::SpliceRejected { scope, source_result_event, .. } => Ok(Command::RejectSplice {
                scope: *scope,
                source_result_event: *source_result_event,
            }),
            Fact::AdmissionsPaused { .. } => Ok(Command::PauseAdmissions),
            Fact::AdmissionsResumed { .. } => Ok(Command::ResumeAdmissions),
            Fact::SteeringGuidanceQueued { guidance, .. } => {
                Ok(Command::QueueSteeringGuidance { guidance: guidance.clone() })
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

    fn apply_witnessed(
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
                    session,
                    workflow,
                    entry_token,
                    run_salt,
                    verified_contributions,
                );
            }
            TransitionEffect::CreateJob(eff) => {
                self.apply_create_job(event_id, eff, causal_depth);
            }
            TransitionEffect::EnterComposite(eff) => {
                self.apply_enter_composite(event_id, eff, verified_contributions);
            }
            TransitionEffect::RejectCompositeEntry {
                parent_scope,
                parent_continuation,
                next_parent_marking,
                ..
            } => {
                self.apply_reject_composite_entry(
                    event_id,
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
            TransitionEffect::RecordRetryEvidence { job } => {
                let _ = self.jobs.entry(job).and_modify(|job_state| {
                    job_state.doubt.record_evidence(event_id);
                    job_state.latest_event = event_id;
                });
            }
            TransitionEffect::RetryJob { superseded, mut replacement_record } => {
                let _ = self.jobs.entry(superseded).and_modify(|job_state| {
                    job_state.enter_lifecycle(JobLifecycle::Retried, event_id);
                });
                replacement_record.causal_depth = causal_depth;
                self.insert_fresh_job(event_id, replacement_record);
            }
            TransitionEffect::SucceedJob(eff) => {
                self.apply_succeed_job(event_id, eff, verified_contributions);
            }
            TransitionEffect::RecordLateNotification { job, next_count, next_session_count } => {
                let _ = self.jobs.entry(job).and_modify(|job_state| {
                    job_state.late_notifications.insert(event_id);
                    job_state.late_notification_count = next_count;
                });
                self.session_late_notification_count = next_session_count;
            }
            TransitionEffect::AdmitSplice(eff) => self.apply_admit_splice(event_id, eff),
            TransitionEffect::RejectSplice { scope, source_result_event } => {
                self.apply_reject_splice(event_id, scope, source_result_event);
            }
            TransitionEffect::SetSteeringState { next_state } => {
                self.steering_state = next_state;
                self.latest_steering_event = Some(event_id);
                self.submissions_since_steering_event.clear();
            }
            TransitionEffect::QueueSteeringGuidance { guidance } => {
                let _ = self.pending_guidance.try_push(guidance);
                self.latest_guidance_event = Some(event_id);
                self.empty_guidance_submissions.clear();
            }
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
        let consumed = if eff.consumes_pending_guidance {
            self.pending_guidance.take_all()
        } else {
            Vec::new()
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
        if submitted {
            let _ = self.submissions_since_steering_event.insert(event_id);
            if eff.consumes_pending_guidance {
                self.latest_guidance_event = Some(event_id);
            } else {
                let _ = self.empty_guidance_submissions.insert(event_id);
            }
        }
    }

    fn apply_start_session(
        &mut self,
        event_id: EventId,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        entry_token: KernelToken,
        run_salt: Option<SessionRunSalt>,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let marking = workflow.initial_marking(entry_token);
        self.session = Some(session);
        self.session_start_event = Some(event_id);
        self.run_salt = run_salt;
        self.highest_revision = INITIAL_REVISION_ID;
        self.latest_revision_event = None;
        drop(self.token_lineage.insert(
            event_id,
            TokenLineage {
                context_id: *entry_token.data(),
                dep_origins: Vec::new(),
                is_passthrough: false,
                verified_contributions,
            },
        ));
        drop(self.scopes.insert(ROOT_SCOPE_ID, ScopeState::new(None, workflow, marking, event_id)));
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
        self.insert_fresh_job(
            event_id,
            JobRecord {
                job_id: eff.job,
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
        eff: EnterCompositeEffect,
        verified_contributions: Option<VerifiedContributions>,
    ) {
        let dep_origins: Vec<EventId> = eff
            .consumed_pairs
            .iter()
            .filter(|(kind, _)| *kind == PortKind::Dependency)
            .map(|(_, token)| *token.origin())
            .collect();
        drop(self.token_lineage.insert(
            event_id,
            TokenLineage {
                context_id: *eff.entry_token.data(),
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
                Some(CompositeParent {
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
        parent_scope: ScopeInstanceId,
        parent_continuation: ScopeWorkflowOwner,
        next_parent_marking: Marking<KernelToken>,
    ) {
        let _ = self.scopes.entry(parent_scope).and_modify(|parent_state| {
            parent_state.set_marking_for(parent_continuation, next_parent_marking);
            let _ = parent_state.structural_readers_at_current_revision.insert(event_id);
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
        scope: ScopeInstanceId,
        source_result_event: EventId,
    ) {
        drop(self.pending_expansions.remove(&source_result_event));
        let _ = self.scopes.entry(scope).and_modify(|scope_state| {
            let _ = scope_state.structural_readers_at_current_revision.insert(event_id);
        });
    }

    fn verify_witnessed_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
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
            TransitionEffect::CreateJob(_)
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

/// Read-only view over [`ExecutionState`] for scheduling, inspection, and scope rollup.
#[derive(Debug, Clone, Copy)]
pub struct ExecutionView<'a> {
    state: &'a ExecutionState,
}

impl<'a> ExecutionView<'a> {
    /// Return the active `SessionId`, or `None` before `StartSession`.
    #[inline]
    #[must_use]
    pub const fn session_id(&self) -> Option<SessionId> {
        self.state.session
    }

    /// Return the persisted [`SessionRunSalt`] from `StartSession`, if any.
    #[inline]
    #[must_use]
    pub const fn run_salt(&self) -> Option<SessionRunSalt> {
        self.state.run_salt
    }

    /// Return the active durable [`CoordinatorSteeringState`] controlling `Job` admissions.
    #[inline]
    #[must_use]
    pub const fn steering_state(&self) -> CoordinatorSteeringState {
        self.state.steering_state
    }

    /// Borrow the FIFO slice of unconsumed [`SteeringGuidance`] entries queued for the next
    /// submitted `Job`.
    #[inline]
    #[must_use]
    pub fn pending_guidance(&self) -> &'a [SteeringGuidance] {
        self.state.pending_guidance.as_slice()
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
                scope: j.record.scope,
                revision: j.record.revision,
                transition: j.record.transition,
                capability: j.record.capability,
                causal_depth: j.record.causal_depth,
            })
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

    /// Return all data tokens sitting on places where every outgoing arc is guarded
    /// and no outgoing guard matches the token's `GuardTag`.
    #[must_use]
    pub fn unmatched_guarded_tokens(&self) -> Vec<UnmatchedDataToken> {
        let mut unmatched = Vec::new();
        for (&scope_id, scope_state) in &self.state.scopes {
            collect_unmatched_guarded_tokens(
                scope_id,
                &scope_state.active_workflow,
                &scope_state.marking,
                &mut unmatched,
            );
            for cont in scope_state.continuations.values() {
                collect_unmatched_guarded_tokens(
                    scope_id,
                    &cont.workflow,
                    &cont.marking,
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

    /// Return the highest `RevisionId` assigned across all scopes in this `Session`.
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

    /// Return the bounded [`SessionLateNotificationCount`] recorded across the entire `Session`.
    #[inline]
    #[must_use]
    pub const fn session_late_notification_count(&self) -> SessionLateNotificationCount {
        self.state.session_late_notification_count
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
                atomic,
                &mut ready,
            );
            for cont in scope_state.continuations.values() {
                collect_ready_transitions(
                    scope_id,
                    scope_state.active_revision,
                    &cont.workflow,
                    &cont.marking,
                    atomic,
                    &mut ready,
                );
            }
        }
        ready
    }
}

fn collect_ready_transitions(
    scope: ScopeInstanceId,
    revision: RevisionId,
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    marking: &Marking<KernelToken>,
    atomic: bool,
    out: &mut Vec<ReadyTransition>,
) {
    for transition in wf.net().transitions() {
        if transition.is_atomic() != atomic {
            continue;
        }
        if let Some(selected_indices) = find_matching_indices(transition.inputs(), marking) {
            out.push(ReadyTransition {
                scope,
                revision,
                transition: transition.id(),
                selected_indices,
            });
        }
    }
}

fn collect_unmatched_guarded_tokens(
    scope: ScopeInstanceId,
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    marking: &Marking<KernelToken>,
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
        for (token_index, &token) in tokens.iter().enumerate() {
            let matched = outgoing_ports
                .iter()
                .any(|port| port.guard().is_some_and(|g| token.matches_guard(g)));
            if !matched {
                out.push(UnmatchedDataToken { scope, place, token_index, token });
            }
        }
    }
}

fn derive_composite_entry_outcome(consumed_pairs: &[(PortKind, KernelToken)]) -> GuardTag {
    check_composite_entry_outcome(
        consumed_pairs.first().map(|(_, token)| *token.tag()),
        DEFAULT_COMPOSITE_ENTRY_OUTCOME,
    )
}

fn single_dependency_context_id(consumed_pairs: &[(PortKind, KernelToken)]) -> Option<ContextId> {
    let mut dep_tokens = consumed_pairs
        .iter()
        .filter(|(kind, _)| *kind == PortKind::Dependency)
        .map(|(_, token)| (*token.origin(), *token.data()));
    let (first_origin, first_id) = dep_tokens.next()?;
    dep_tokens.all(|(origin, id)| origin == first_origin && id == first_id).then_some(first_id)
}

fn has_distinct_dependency_contexts(consumed_pairs: &[(PortKind, KernelToken)]) -> bool {
    let mut dep_tokens = consumed_pairs
        .iter()
        .filter(|(kind, _)| *kind == PortKind::Dependency)
        .map(|(_, token)| (*token.origin(), *token.data()));
    let Some((first_origin, first_id)) = dep_tokens.next() else {
        return false;
    };
    dep_tokens.any(|(origin, id)| origin != first_origin || id != first_id)
}

type BorrowedSliceJoin<'a, Item> = (Vec<&'a [Item]>, usize);
type VerifiedSliceJoin<'a, Item> = (Vec<&'a [Item]>, usize, VerifiedContributions);
type BorrowedJoinPlan<'a, Item> = (Vec<&'a [Item]>, usize, Option<VerifiedContributions>);

impl ExecutionState {
    fn check_dependency_join_bounds<Item: Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &ContextStore<Item>,
    ) -> Result<(), KernelError> {
        self.collect_dependency_join_slices(tokens, store).map(|_| ())
    }

    fn join_dependency_contexts<Item: Clone + Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &ContextStore<Item>,
    ) -> Result<Context<Item>, KernelError> {
        self.join_dependency_contexts_with_contributions(tokens, store).map(|(ctx, _)| ctx)
    }

    fn collect_dependency_join_slices<'a, Item: Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &'a ContextStore<Item>,
    ) -> Result<BorrowedJoinPlan<'a, Item>, KernelError> {
        let mut dep_origins = Vec::new();
        let mut dep_contexts = Vec::new();
        for (kind, token) in tokens {
            if *kind == PortKind::Dependency {
                let ctx_id = *token.data();
                let Some(ctx) = store.get(ctx_id) else {
                    return Err(KernelError::MissingContext(ctx_id));
                };
                dep_origins.push(*token.origin());
                dep_contexts.push(ctx);
            }
        }
        if dep_contexts.is_empty() {
            return Ok((
                Vec::new(),
                0,
                Some(VerifiedContributionSet {
                    witness: store.provenance_witness(),
                    entries: Arc::from([]),
                }),
            ));
        }
        if dep_contexts.len() == 1 {
            let contribs = self
                .token_lineage
                .get(&dep_origins[0])
                .and_then(|lineage| lineage.verified_contributions.as_ref())
                .filter(|contribs| contribs.is_valid_for(store))
                .cloned();
            if contribs.is_none()
                && let Some(nodes) = collect_indexed_lineage(&dep_origins, &self.token_lineage)
            {
                drop(collect_lineage_contexts(&nodes, store)?);
            }
            return Ok((vec![dep_contexts[0].items()], dep_contexts[0].len(), contribs));
        }
        if let Some((slices, total_len, contribs)) =
            join_slices_with_verified_contributions(&dep_origins, &self.token_lineage, store)?
        {
            return Ok((slices, total_len, Some(contribs)));
        }
        if let Some((slices, total_len)) =
            try_provenance_join_slices(&dep_origins, &self.token_lineage, store)?
        {
            return Ok((slices, total_len, None));
        }
        let slices: Vec<&'a [Item]> = dep_contexts.iter().map(|ctx| ctx.items()).collect();
        let prefix_len = common_prefix_len(&slices);
        let mut total_len = prefix_len;
        let mut parts: Vec<&'a [Item]> = Vec::with_capacity(slices.len() + 1);
        parts.push(&slices[0][..prefix_len]);
        for slice in &slices {
            let suffix = &slice[prefix_len..];
            if suffix.len() > MAX_CONTEXT_ITEMS - total_len {
                return Err(KernelError::Context(ContextError::LimitExceeded));
            }
            total_len += suffix.len();
            parts.push(suffix);
        }
        let _ = check_slices_byte_limit(&parts).map_err(KernelError::Context)?;
        Ok((parts, total_len, None))
    }

    fn join_dependency_contexts_with_contributions<Item: Clone + Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &ContextStore<Item>,
    ) -> Result<(Context<Item>, Option<VerifiedContributions>), KernelError> {
        let (slices, _total_len, contribs) = self.collect_dependency_join_slices(tokens, store)?;
        Context::try_from_slices(&slices)
            .map(|context| (context, contribs))
            .map_err(KernelError::Context)
    }
}

fn join_slices_with_verified_contributions<'a, Item: Eq + ContextItemBytes>(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
    store: &'a ContextStore<Item>,
) -> Result<Option<VerifiedSliceJoin<'a, Item>>, KernelError> {
    let mut flat_contribs: Vec<&VerifiedContribution> = Vec::new();
    let mut keys_and_lens: Vec<((u16, u64), usize)> = Vec::new();
    for root in roots {
        let Some(contribs) = lineage
            .get(root)
            .and_then(|node| node.verified_contributions.as_ref())
            .filter(|contribs| contribs.is_valid_for(store))
        else {
            return Ok(None);
        };
        for contrib in contribs.entries.iter() {
            flat_contribs.push(contrib);
            keys_and_lens.push((
                (*contrib.event_id.producer(), *contrib.event_id.seq()),
                contrib.delta_end - contrib.delta_start,
            ));
        }
    }

    let Some((kept_indices, total_len)) = dedup_contributions_in_port_order(&keys_and_lens) else {
        return Err(KernelError::Context(ContextError::LimitExceeded));
    };
    let merged: Vec<VerifiedContribution> =
        kept_indices.into_iter().map(|idx| flat_contribs[idx].clone()).collect();
    let slices: Vec<&'a [Item]> = merged
        .iter()
        .filter_map(|contrib| {
            store
                .get(contrib.context_id)
                .and_then(|ctx| ctx.items().get(contrib.delta_start..contrib.delta_end))
        })
        .collect();
    let _ = check_slices_byte_limit(&slices).map_err(KernelError::Context)?;
    Ok(Some((
        slices,
        total_len,
        VerifiedContributionSet { witness: store.provenance_witness(), entries: Arc::from(merged) },
    )))
}

struct IndexedLineageNode {
    context_id: ContextId,
    parent_indices: Vec<usize>,
    is_passthrough: bool,
}

fn collect_indexed_lineage(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
) -> Option<Vec<IndexedLineageNode>> {
    let mut visited = BTreeSet::new();
    let mut idx_by_event: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut nodes: Vec<IndexedLineageNode> = Vec::new();
    let mut stack: Vec<(EventId, Option<&TokenLineage>)> = Vec::new();

    for &root in roots.iter().rev() {
        stack.push((root, None));
    }

    while let Some((event_id, expanded_node)) = stack.pop() {
        if let Some(node) = expanded_node {
            let parent_indices: Vec<usize> = node
                .dep_origins
                .iter()
                .filter_map(|parent| idx_by_event.get(parent).copied())
                .collect();
            let idx = nodes.len();
            let _ = idx_by_event.insert(event_id, idx);
            nodes.push(IndexedLineageNode {
                context_id: node.context_id,
                parent_indices,
                is_passthrough: node.is_passthrough,
            });
            continue;
        }
        if !visited.insert(event_id) {
            continue;
        }
        let node = lineage.get(&event_id)?;
        stack.push((event_id, Some(node)));
        for &parent in node.dep_origins.iter().rev() {
            if !visited.contains(&parent) {
                stack.push((parent, None));
            }
        }
    }
    Some(nodes)
}

fn collect_lineage_contexts<'a, Item>(
    nodes: &[IndexedLineageNode],
    store: &'a ContextStore<Item>,
) -> Result<Vec<&'a Context<Item>>, KernelError> {
    let mut contexts = Vec::with_capacity(nodes.len());
    for node in nodes {
        let Some(ctx) = store.get(node.context_id) else {
            return Err(KernelError::MissingContext(node.context_id));
        };
        contexts.push(ctx);
    }
    Ok(contexts)
}

fn try_provenance_join_slices<'a, Item: Eq + ContextItemBytes>(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
    store: &'a ContextStore<Item>,
) -> Result<Option<BorrowedSliceJoin<'a, Item>>, KernelError> {
    let Some(nodes) = collect_indexed_lineage(roots, lineage) else {
        return Ok(None);
    };
    let node_contexts = collect_lineage_contexts(&nodes, store)?;
    let mut deltas: Vec<&'a [Item]> = Vec::with_capacity(nodes.len());
    let mut delta_lens: Vec<usize> = Vec::with_capacity(nodes.len());
    let mut node_contribs: Vec<Vec<usize>> = Vec::with_capacity(nodes.len());
    let mut seen_stamp: Vec<usize> = vec![0; nodes.len()];

    for (idx, (node, ctx)) in nodes.iter().zip(node_contexts.iter()).enumerate() {
        let items = ctx.items();
        let stamp = idx + 1;
        let mut my_contribs = Vec::new();

        let prefix_len = if node.parent_indices.is_empty() {
            0
        } else {
            let mut pos = 0usize;
            for &parent_idx in &node.parent_indices {
                for &anc_idx in &node_contribs[parent_idx] {
                    if seen_stamp[anc_idx] == stamp {
                        continue;
                    }
                    seen_stamp[anc_idx] = stamp;
                    let anc_delta = deltas[anc_idx];
                    if !items.get(pos..).is_some_and(|rest| rest.starts_with(anc_delta)) {
                        return Ok(None);
                    }
                    pos += anc_delta.len();
                    my_contribs.push(anc_idx);
                }
            }
            pos
        };

        if node.is_passthrough && items.len() != prefix_len {
            return Ok(None);
        }

        let delta = &items[prefix_len..];
        if !delta.is_empty() {
            my_contribs.push(idx);
        }
        deltas.push(delta);
        delta_lens.push(delta.len());
        node_contribs.push(my_contribs);
    }

    let Some(total_len) = checked_provenance_join_len(&delta_lens) else {
        return Err(KernelError::Context(ContextError::LimitExceeded));
    };
    let _ = check_slices_byte_limit(&deltas).map_err(KernelError::Context)?;
    Ok(Some((deltas, total_len)))
}

fn dedup_causes(ids: &[EventId]) -> Vec<EventId> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

type ConsumedInputs<'a> =
    (&'a Transition<CapabilityId, GuardTag>, Marking<KernelToken>, Vec<(PortKind, KernelToken)>);

fn consume_enabled_inputs<'a>(
    net: &'a PetriNet<CapabilityId, GuardTag>,
    marking: &Marking<KernelToken>,
    transition_id: TransitionId,
    selected_indices: &[usize],
) -> Result<ConsumedInputs<'a>, KernelError> {
    let Some(transition) = net.transition(transition_id) else {
        return Err(KernelError::Petri(FireError::UnknownTransition(transition_id)));
    };
    let inputs = transition.inputs();
    if selected_indices.len() != inputs.len() {
        return Err(KernelError::Petri(FireError::InputArityMismatch {
            expected: inputs.len(),
            actual: selected_indices.len(),
        }));
    }

    let mut seen = BTreeSet::new();
    let mut consumed = Vec::with_capacity(inputs.len());
    let mut removals: BTreeMap<PlaceId, Vec<usize>> = BTreeMap::new();
    for (port_index, (port, &token_index)) in inputs.iter().zip(selected_indices.iter()).enumerate()
    {
        let place = port.place();
        let tokens = marking.tokens_at(place);
        let Some(&token) = tokens.get(token_index) else {
            return Err(KernelError::Petri(FireError::TokenIndexOutOfBounds {
                place,
                index: token_index,
                available: tokens.len(),
            }));
        };
        if !seen.insert((place, token_index)) {
            return Err(KernelError::Petri(FireError::DuplicateTokenSelection {
                place,
                index: token_index,
            }));
        }
        if let Some(guard) = port.guard()
            && !token.matches_guard(guard)
        {
            return Err(KernelError::Petri(FireError::GuardMismatch { place, port_index }));
        }
        consumed.push((port.kind(), token));
        removals.entry(place).or_default().push(token_index);
    }

    let mut next_marking = marking.clone();
    for (place, mut indices) in removals {
        indices.sort_unstable();
        for idx in indices.into_iter().rev() {
            let _ = next_marking.remove_at(place, idx);
        }
    }

    Ok((transition, next_marking, consumed))
}

fn find_matching_indices(
    inputs: &[InputPort<GuardTag>],
    marking: &Marking<KernelToken>,
) -> Option<Vec<usize>> {
    let mut ports_by_place: BTreeMap<PlaceId, Vec<(usize, Option<u16>)>> = BTreeMap::new();
    for (port_idx, port) in inputs.iter().enumerate() {
        ports_by_place
            .entry(port.place())
            .or_default()
            .push((port_idx, port.guard().map(|tag| tag.as_u16())));
    }

    let mut chosen = vec![0; inputs.len()];
    for (place, ports) in ports_by_place {
        let tokens = marking.tokens_at(place);
        let place_guards: Vec<Option<u16>> = ports.iter().map(|&(_, guard)| guard).collect();
        let token_tags: Vec<u16> = tokens.iter().map(|token| token.tag().as_u16()).collect();
        let assigned = assign_place_ports_greedy(&place_guards, &token_tags)?;
        for ((port_idx, _), token_idx) in ports.into_iter().zip(assigned) {
            chosen[port_idx] = token_idx;
        }
    }

    Some(chosen)
}

#[cfg(test)]
#[path = "../tests/unit/state.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/state.rs"]
mod proptests;
