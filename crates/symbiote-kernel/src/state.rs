//! Witnessed transition authority, replay-derived `ExecutionState`, and read-only `ExecutionView`.

use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use symbiote_context::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreWitness,
    EffectiveInput, MAX_CONTEXT_ITEMS, check_slices_byte_limit, common_prefix_len,
};
use symbiote_event_log::{
    Accepted, CausalDepth, DEFAULT_MAX_EVENTS, EventId, EventLog, Proposal, Refusal,
};
use symbiote_petri::{
    ExitOutputFanout, FireError, GuardTag, GuardedToken, InputPort, IsolatedSplice, Marking,
    PetriNet, PlaceId, PortKind, SpliceError, SpliceReservation, SplicedWorkflowNet, Transition,
    TransitionBody, TransitionId, WorkflowNet,
};

use crate::domain::{
    CapabilityId, CompositeEntryRejectionReason, EpochMillis, ExpansionState, FailureKind,
    INITIAL_REVISION_ID, JobId, JobPhase, KernelToken, LateNotificationCount,
    MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_LATE_NOTIFICATIONS_PER_SESSION, MAX_RETRY_EVIDENCE_PER_JOB,
    ROOT_SCOPE_ID, RetryEvidenceCount, RetrySafetyEvidence, RevisionId, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, SessionId, SessionLateNotificationCount, SessionRunSalt,
    SpliceAdmissibility, SpliceRejectionReason,
};
use crate::proofs::{
    DEFAULT_COMPOSITE_ENTRY_OUTCOME, ExpansionAction, LifecycleAction, ScopeAction, ScopeRole,
    check_composite_entry_outcome, check_expansion_resolution, check_phase_transition,
    check_retry_evidence_allowed, check_revision_strictly_increasing, check_scope_action,
    check_session_late_notification_allowed, check_splice_admissibility,
    checked_provenance_join_len,
};
use crate::protocol::{
    Command, CompositeEntryInput, CreatedJobSummary, Fact, JobRecord, KernelError, ReadyTransition,
    ScopeRollup, UnmatchedDataToken,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompositeParent {
    parent_scope: ScopeInstanceId,
    parent_continuation: Option<RevisionId>,
    parent_transition: TransitionId,
    enter_event: EventId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContinuationState {
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    marking: Marking<KernelToken>,
    target_owner: Option<RevisionId>,
    target_outputs: Vec<PlaceId>,
    spliced_targets: BTreeSet<TransitionId>,
}

#[derive(Debug)]
enum SplicePlan {
    Structural {
        owner: Option<RevisionId>,
        target: TransitionId,
        spliced: SplicedWorkflowNet<CapabilityId, GuardTag>,
    },
    Isolated {
        owner: Option<RevisionId>,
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
    continuation_transitions: BTreeMap<TransitionId, RevisionId>,
    continuations: BTreeMap<RevisionId, ContinuationState>,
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
            continuations: BTreeMap::new(),
            latest_structural_event: start_event,
            structural_readers_at_current_revision: BTreeSet::new(),
            output_state: ScopeOutputState::Pending,
        }
    }

    fn transition_owner(&self, transition: TransitionId) -> Option<RevisionId> {
        self.continuation_transitions.get(&transition).copied()
    }

    fn workflow_for(&self, owner: Option<RevisionId>) -> &WorkflowNet<CapabilityId, GuardTag> {
        owner
            .and_then(|rev| self.continuations.get(&rev))
            .map_or(&self.active_workflow, |cont| &cont.workflow)
    }

    fn marking_for(&self, owner: Option<RevisionId>) -> &Marking<KernelToken> {
        owner
            .and_then(|rev| self.continuations.get(&rev))
            .map_or(&self.marking, |cont| &cont.marking)
    }

    fn set_marking_for(&mut self, owner: Option<RevisionId>, next: Marking<KernelToken>) {
        if let Some(rev) = owner {
            if let Some(cont) = self.continuations.get_mut(&rev) {
                cont.marking = next;
            }
        } else {
            self.marking = next;
        }
    }

    fn emit_tokens(&mut self, owner: Option<RevisionId>, outputs: &[PlaceId], token: KernelToken) {
        for &place in outputs {
            self.emit_token_to_place(owner, place, token);
        }
    }

    fn emit_token_to_place(
        &mut self,
        owner: Option<RevisionId>,
        place: PlaceId,
        token: KernelToken,
    ) {
        let Some(cont_rev) = owner else {
            self.marking.push(place, token);
            return;
        };
        let forward = self.continuations.get_mut(&cont_rev).and_then(|cont| {
            if place == cont.workflow.exit() {
                Some((cont.target_owner, cont.target_outputs.clone()))
            } else {
                cont.marking.push(place, token);
                None
            }
        });
        if let Some((next_owner, targets)) = forward {
            self.emit_tokens(next_owner, &targets, token);
        }
    }

    fn ancestor_terminal_targets(&self, owner: Option<RevisionId>) -> Vec<PlaceId> {
        let mut terminals = Vec::new();
        let mut cursor = owner;
        while let Some(cont_rev) = cursor {
            let Some(cont) = self.continuations.get(&cont_rev) else {
                break;
            };
            let parent_wf = self.workflow_for(cont.target_owner);
            for &out_place in &cont.target_outputs {
                if parent_wf.is_terminal(out_place) {
                    terminals.push(out_place);
                }
            }
            if cont.target_outputs.contains(&parent_wf.exit()) {
                cursor = cont.target_owner;
            } else {
                break;
            }
        }
        terminals
    }

    fn collect_scope_reservations(
        &self,
        exclude_owner: Option<RevisionId>,
    ) -> (Vec<PlaceId>, Vec<TransitionId>, usize, usize) {
        let mut reserved_places = Vec::new();
        let mut reserved_transitions = Vec::new();
        let mut extra_logical_places = 0usize;
        let mut extra_transitions = 0usize;

        if exclude_owner.is_some() {
            reserved_places.extend_from_slice(self.active_workflow.net().places());
            reserved_transitions
                .extend(self.active_workflow.net().transitions().iter().map(Transition::id));
            // Subtract 1 to offset the excluded continuation's own `exit` place
            // so `owner_wf.places.len() + extra_logical_places` equals exact logical places.
            extra_logical_places = extra_logical_places
                .saturating_add(self.active_workflow.net().places().len().saturating_sub(1));
            extra_transitions =
                extra_transitions.saturating_add(self.active_workflow.net().transitions().len());
        }

        for (&rev, cont) in &self.continuations {
            if exclude_owner == Some(rev) {
                continue;
            }
            reserved_places.extend_from_slice(cont.workflow.net().places());
            reserved_transitions
                .extend(cont.workflow.net().transitions().iter().map(Transition::id));
            extra_logical_places = extra_logical_places
                .saturating_add(cont.workflow.net().places().len().saturating_sub(1));
            extra_transitions =
                extra_transitions.saturating_add(cont.workflow.net().transitions().len());
        }

        (reserved_places, reserved_transitions, extra_logical_places, extra_transitions)
    }

    fn ancestor_exit_fanout(&self, owner: Option<RevisionId>) -> ExitOutputFanout {
        let Some(cont) = owner.and_then(|cont_rev| self.continuations.get(&cont_rev)) else {
            return ExitOutputFanout::ONE;
        };
        let parent_wf = self.workflow_for(cont.target_owner);
        let parent_exit_weight = self.ancestor_exit_fanout(cont.target_owner).as_usize();
        let total = cont.target_outputs.iter().fold(0usize, |acc, &out_place| {
            let weight = if out_place == parent_wf.exit() { parent_exit_weight } else { 1 };
            acc.saturating_add(weight)
        });
        ExitOutputFanout::try_from_usize(total).unwrap_or(ExitOutputFanout::MAX)
    }

    fn plan_splice(
        &self,
        target: TransitionId,
        child: &WorkflowNet<CapabilityId, GuardTag>,
    ) -> Result<SplicePlan, SpliceError> {
        let owner = self.transition_owner(target);
        let (reserved_places, reserved_transitions, extra_logical_places, extra_transitions) =
            self.collect_scope_reservations(owner);
        let ancestor_terminals = self.ancestor_terminal_targets(owner);
        let exit_output_fanout = self.ancestor_exit_fanout(owner);
        let reservation = SpliceReservation::empty()
            .with_reserved_places(&reserved_places)
            .with_reserved_transitions(&reserved_transitions)
            .with_extra_logical_places(extra_logical_places)
            .with_extra_transitions(extra_transitions)
            .with_extra_terminal_targets(&ancestor_terminals)
            .with_exit_output_fanout(exit_output_fanout);
        let owner_wf = self.workflow_for(owner);
        let already_spliced = match owner {
            None => self.spliced_targets.contains(&target),
            Some(rev) => {
                self.continuations.get(&rev).is_some_and(|c| c.spliced_targets.contains(&target))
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
    in_doubt_event: Option<EventId>,
    cancel_requested_event: Option<EventId>,
    cancel_acknowledged_event: Option<EventId>,
    retry_evidence_events: BTreeMap<EventId, RetrySafetyEvidence>,
    retry_evidence_count: RetryEvidenceCount,
    late_notifications: SortedEventIds,
    late_notification_count: LateNotificationCount,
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
    owner: Option<RevisionId>,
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
    parent_continuation: Option<RevisionId>,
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
    parent_continuation: Option<RevisionId>,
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
    scope: ScopeInstanceId,
    owner: Option<RevisionId>,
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
        parent_continuation: Option<RevisionId>,
        transition: TransitionId,
        consumed_pairs: Vec<(PortKind, KernelToken)>,
        reason: CompositeEntryRejectionReason,
        next_parent_marking: Marking<KernelToken>,
    },
    ExitComposite(ExitCompositeEffect),
    UpdatePhase {
        job: JobId,
        next_phase: JobPhase,
        deadline_epoch_ms: Option<EpochMillis>,
        mark_in_doubt: bool,
        mark_cancel_acknowledged: bool,
    },
    RecordRetryEvidence {
        job: JobId,
        evidence: RetrySafetyEvidence,
        next_count: RetryEvidenceCount,
    },
    RetryJob {
        superseded: JobId,
        replacement_record: JobRecord,
    },
    RequestCancel {
        job: JobId,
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
    run_salt: Option<SessionRunSalt>,
    highest_revision: RevisionId,
    latest_revision_event: Option<EventId>,
    scopes: BTreeMap<ScopeInstanceId, ScopeState>,
    jobs: BTreeMap<JobId, JobState>,
    session_late_notification_count: SessionLateNotificationCount,
    pending_expansions: BTreeMap<EventId, PendingExpansion>,
    token_lineage: BTreeMap<EventId, TokenLineage>,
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
            run_salt: None,
            highest_revision: INITIAL_REVISION_ID,
            latest_revision_event: None,
            scopes: BTreeMap::new(),
            jobs: BTreeMap::new(),
            session_late_notification_count: SessionLateNotificationCount::ZERO,
            pending_expansions: BTreeMap::new(),
            token_lineage: BTreeMap::new(),
        }
    }

    /// Create an empty `ExecutionState` with an explicit `EventLog` event limit.
    #[must_use]
    pub const fn with_max_events(max_events: usize) -> Self {
        Self {
            log: EventLog::with_max_events(max_events),
            session: None,
            run_salt: None,
            highest_revision: INITIAL_REVISION_ID,
            latest_revision_event: None,
            scopes: BTreeMap::new(),
            jobs: BTreeMap::new(),
            session_late_notification_count: SessionLateNotificationCount::ZERO,
            pending_expansions: BTreeMap::new(),
            token_lineage: BTreeMap::new(),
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
        let validated = self.validate_command(event_id, command).and_then(|witnessed| {
            let verified_contributions = self.verify_witnessed_contexts(&witnessed, contexts)?;
            Ok((witnessed, verified_contributions))
        });
        self.apply_validated_with_persist(event_id, validated, persist)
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
                if self.log.rejected().len() >= self.log.max_rejected() {
                    return Ok(Err(Refusal::CapacityExceeded));
                }
                let refusal = Refusal::DomainRejected(err);
                persist(Err((event_id, &refusal)))?;
                let _ = self.log.record_rejected(event_id);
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
    /// using [`DEFAULT_MAX_EVENTS`] as the `EventLog` event limit.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// causal `EventLog` admission, or recorded `CausalDepth`.
    pub fn replay(events: &[Accepted<Fact>]) -> Result<Self, KernelError> {
        Self::replay_with_max_events(events, DEFAULT_MAX_EVENTS)
    }

    /// Reconstruct an entire [`ExecutionState`] purely from accepted [`Fact`]s
    /// with an explicit `EventLog` event limit.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// causal `EventLog` admission, `max_events` capacity, or recorded `CausalDepth`.
    pub fn replay_with_max_events(
        events: &[Accepted<Fact>],
        max_events: usize,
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
    /// verifying every `ContextId` against `contexts`, using [`DEFAULT_MAX_EVENTS`].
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
        Self::replay_with_contexts_and_max_events(events, contexts, DEFAULT_MAX_EVENTS)
    }

    /// Reconstruct an entire [`ExecutionState`] from accepted [`Fact`]s while
    /// verifying every `ContextId` against `contexts`, with an explicit
    /// `EventLog` event limit.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError`] when any fact violates kernel transition laws,
    /// `contexts` verification, causal `EventLog` admission, `max_events`
    /// capacity, or recorded `CausalDepth`.
    pub fn replay_with_contexts_and_max_events<Item: Clone + Eq + Hash + ContextItemBytes>(
        events: &[Accepted<Fact>],
        contexts: &ContextStore<Item>,
        max_events: usize,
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
            Command::SubmitJob { job, deadline_epoch_ms } => {
                self.validate_submit_job(event_id, job, deadline_epoch_ms)
            }
            Command::MarkRunning { job } => {
                self.validate_simple_phase(event_id, job, LifecycleAction::MarkRunning)
            }
            Command::MarkInDoubt { job } => {
                self.validate_simple_phase(event_id, job, LifecycleAction::MarkInDoubt)
            }
            Command::ReconcileRunning { job } => {
                self.validate_simple_phase(event_id, job, LifecycleAction::ReconcileRunning)
            }
            Command::RecordRetryEvidence { job, evidence } => {
                self.validate_record_retry_evidence(event_id, job, evidence, mode)
            }
            Command::RetryJob { superseded, replacement, evidence_event } => {
                self.validate_retry_job(event_id, superseded, replacement, evidence_event)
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
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let Some(outcome) = check_phase_transition(
            job_state.record.phase,
            job_state.record.cancel_requested,
            false,
            LifecycleAction::Submit,
        ) else {
            return Err(KernelError::InvalidPhaseTransition { job, phase: job_state.record.phase });
        };
        let causes = vec![job_state.latest_event];
        Ok(WitnessedTransition {
            event_id,
            fact: Fact::JobSubmitted { job, deadline_epoch_ms, causes },
            effect: TransitionEffect::UpdatePhase {
                job,
                next_phase: outcome.next_phase,
                deadline_epoch_ms,
                mark_in_doubt: false,
                mark_cancel_acknowledged: false,
            },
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
        let Some(outcome) = check_phase_transition(
            job_state.record.phase,
            job_state.record.cancel_requested,
            false,
            action,
        ) else {
            return Err(KernelError::InvalidPhaseTransition { job, phase: job_state.record.phase });
        };
        let causes = vec![job_state.latest_event];
        let fact = match action {
            LifecycleAction::MarkInDoubt => Fact::JobInDoubt { job, causes },
            _ => Fact::JobRunning { job, causes },
        };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdatePhase {
                job,
                next_phase: outcome.next_phase,
                deadline_epoch_ms: None,
                mark_in_doubt: matches!(action, LifecycleAction::MarkInDoubt),
                mark_cancel_acknowledged: false,
            },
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
        let next_count = match mode {
            ValidationMode::Live => {
                let Some(next_count) = check_retry_evidence_allowed(
                    job_state.record.phase,
                    job_state.record.cancel_requested,
                    job_state.retry_evidence_count,
                ) else {
                    if job_state.record.phase != JobPhase::InDoubt {
                        return Err(KernelError::InvalidPhaseTransition {
                            job,
                            phase: job_state.record.phase,
                        });
                    }
                    if job_state.record.cancel_requested {
                        return Err(KernelError::CancelRequestedForbidsRetry(job));
                    }
                    return Err(KernelError::RetryEvidenceLimitExceeded {
                        job,
                        max: MAX_RETRY_EVIDENCE_PER_JOB,
                    });
                };
                next_count
            }
            ValidationMode::Replay => {
                if job_state.record.phase != JobPhase::InDoubt {
                    return Err(KernelError::InvalidPhaseTransition {
                        job,
                        phase: job_state.record.phase,
                    });
                }
                job_state.retry_evidence_count.increment().unwrap_or(RetryEvidenceCount::MAX)
            }
        };
        let mut raw_causes = Vec::with_capacity(2);
        raw_causes.extend(job_state.in_doubt_event);
        raw_causes.push(job_state.latest_event);
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::RetryEvidenceRecorded { job, evidence, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::RecordRetryEvidence { job, evidence, next_count },
        })
    }

    fn validate_retry_job(
        &self,
        event_id: EventId,
        superseded: JobId,
        replacement: JobId,
        evidence_event: EventId,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&superseded) else {
            return Err(KernelError::UnknownJob(superseded));
        };
        if self.jobs.contains_key(&replacement) {
            return Err(KernelError::DuplicateJob(replacement));
        }
        let has_evidence = job_state.retry_evidence_events.contains_key(&evidence_event);
        if check_phase_transition(
            job_state.record.phase,
            job_state.record.cancel_requested,
            has_evidence,
            LifecycleAction::Retry,
        )
        .is_none()
        {
            if job_state.record.phase != JobPhase::InDoubt {
                return Err(KernelError::InvalidPhaseTransition {
                    job: superseded,
                    phase: job_state.record.phase,
                });
            }
            if job_state.record.cancel_requested {
                return Err(KernelError::CancelRequestedForbidsRetry(superseded));
            }
            return Err(KernelError::RetryEvidenceNotFound { job: superseded, evidence_event });
        }
        let mut raw_causes = vec![evidence_event];
        raw_causes.extend(job_state.in_doubt_event);
        raw_causes.push(job_state.latest_event);
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::JobRetried { superseded, replacement, evidence_event, causes };
        let replacement_record = JobRecord {
            job_id: replacement,
            scope: job_state.record.scope,
            revision: job_state.record.revision,
            transition: job_state.record.transition,
            capability: job_state.record.capability,
            phase: JobPhase::Created,
            cancel_requested: false,
            input_tokens: job_state.record.input_tokens.clone(),
            causal_depth: CausalDepth::ZERO,
            deadline_epoch_ms: None,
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
        if !matches!(job_state.record.phase, JobPhase::Submitted | JobPhase::Running) {
            return Err(KernelError::InvalidPhaseTransition { job, phase: job_state.record.phase });
        }
        if job_state.record.cancel_requested {
            return Err(KernelError::CancelAlreadyRequested(job));
        }
        let fact = Fact::CancelRequested { job, causes: vec![job_state.latest_event] };
        Ok(WitnessedTransition { event_id, fact, effect: TransitionEffect::RequestCancel { job } })
    }

    fn validate_acknowledge_cancel(
        &self,
        event_id: EventId,
        job: JobId,
        cancel_event: Option<EventId>,
    ) -> Result<WitnessedTransition, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        let Some(outcome) = check_phase_transition(
            job_state.record.phase,
            job_state.record.cancel_requested,
            false,
            LifecycleAction::AcknowledgeCancel,
        ) else {
            if job_state.record.phase != JobPhase::Running {
                return Err(KernelError::InvalidPhaseTransition {
                    job,
                    phase: job_state.record.phase,
                });
            }
            return Err(KernelError::CancelNotRequested(job));
        };
        if let Some(supplied) = cancel_event {
            let Some(expected) = job_state.cancel_requested_event else {
                return Err(KernelError::CancelNotRequested(job));
            };
            if supplied != expected {
                return Err(KernelError::CancelRequestMismatch { job, expected, supplied });
            }
        }
        let mut raw_causes = Vec::with_capacity(2);
        raw_causes.extend(job_state.cancel_requested_event);
        raw_causes.push(job_state.latest_event);
        let causes = dedup_causes(&raw_causes);
        let fact = Fact::CancelAcknowledged { job, causes };
        Ok(WitnessedTransition {
            event_id,
            fact,
            effect: TransitionEffect::UpdatePhase {
                job,
                next_phase: outcome.next_phase,
                deadline_epoch_ms: None,
                mark_in_doubt: false,
                mark_cancel_acknowledged: true,
            },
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
        if job_state.record.phase == JobPhase::CancelObserved {
            return Err(KernelError::ObservedCancellationForbidsSuccess(job));
        }
        let Some(_transition_outcome) = check_phase_transition(
            job_state.record.phase,
            job_state.record.cancel_requested,
            false,
            LifecycleAction::Succeed,
        ) else {
            return Err(KernelError::InvalidPhaseTransition { job, phase: job_state.record.phase });
        };
        let (owner, output_places) =
            self.scopes.get(&job_state.record.scope).map_or((None, Vec::new()), |s| {
                (
                    s.transition_owner(job_state.record.transition),
                    s.declared_outputs
                        .get(&job_state.record.transition)
                        .cloned()
                        .unwrap_or_default(),
                )
            });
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
        if job_state.record.phase == JobPhase::CancelObserved
            && !matches!(reason, FailureKind::Cancelled | FailureKind::TimedOut)
        {
            return Err(KernelError::InvalidObservedCancelFailure { job, reason });
        }
        let Some(outcome) = check_phase_transition(
            job_state.record.phase,
            job_state.record.cancel_requested,
            false,
            LifecycleAction::Fail(reason),
        ) else {
            return Err(KernelError::InvalidPhaseTransition { job, phase: job_state.record.phase });
        };
        let fact = if outcome.next_phase == JobPhase::Cancelled {
            let causes = if let Some(ack) = job_state.cancel_acknowledged_event {
                vec![ack]
            } else if let Some(req) = job_state.cancel_requested_event {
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
            effect: TransitionEffect::UpdatePhase {
                job,
                next_phase: outcome.next_phase,
                deadline_epoch_ms: None,
                mark_in_doubt: false,
                mark_cancel_acknowledged: false,
            },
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
        let (next_count, next_session_count) = match mode {
            ValidationMode::Live => {
                let Some(pair) = check_session_late_notification_allowed(
                    job_state.record.phase,
                    job_state.late_notification_count,
                    self.session_late_notification_count,
                ) else {
                    if !matches!(
                        job_state.record.phase,
                        JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled
                    ) {
                        return Err(KernelError::LateNotificationRequiresTerminalPredecessor {
                            job,
                            phase: job_state.record.phase,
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
                if !matches!(
                    job_state.record.phase,
                    JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled
                ) {
                    return Err(KernelError::LateNotificationRequiresTerminalPredecessor {
                        job,
                        phase: job_state.record.phase,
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

    fn scope(&self, scope: ScopeInstanceId) -> Result<&ScopeState, KernelError> {
        self.scopes.get(&scope).ok_or(KernelError::UnknownScope(scope))
    }

    fn job_running_command(&self, job: JobId) -> Result<Command, KernelError> {
        let Some(job_state) = self.jobs.get(&job) else {
            return Err(KernelError::UnknownJob(job));
        };
        if job_state.record.phase == JobPhase::InDoubt {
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

    fn command_from_fact(&self, event_id: EventId, fact: &Fact) -> Result<Command, KernelError> {
        match fact {
            Fact::SessionStarted {
                session,
                workflow,
                initial_context_id,
                entry_outcome,
                run_salt,
                ..
            } => Ok(Command::StartSession {
                session: *session,
                workflow: workflow.clone(),
                initial_context_id: *initial_context_id,
                entry_outcome: *entry_outcome,
                run_salt: *run_salt,
            }),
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
                let exit_token_index =
                    self.find_replay_exit_index(event_id, *child_scope, *exit_token)?;
                Ok(Command::ExitComposite { child_scope: *child_scope, exit_token_index })
            }
            Fact::JobSubmitted { job, deadline_epoch_ms, .. } => {
                Ok(Command::SubmitJob { job: *job, deadline_epoch_ms: *deadline_epoch_ms })
            }
            Fact::JobRunning { job, .. } => self.job_running_command(*job),
            Fact::JobInDoubt { job, .. } => Ok(Command::MarkInDoubt { job: *job }),
            Fact::RetryEvidenceRecorded { job, evidence, .. } => {
                Ok(Command::RecordRetryEvidence { job: *job, evidence: *evidence })
            }
            Fact::JobRetried { superseded, replacement, evidence_event, .. } => {
                Ok(Command::RetryJob {
                    superseded: *superseded,
                    replacement: *replacement,
                    evidence_event: *evidence_event,
                })
            }
            Fact::CancelRequested { job, .. } => Ok(Command::RequestCancel { job: *job }),
            Fact::CancelAcknowledged { job, .. } => {
                Ok(Command::AcknowledgeCancel { job: *job, cancel_event: None })
            }
            Fact::JobSucceeded { job, outcome, output_context_id, proposed_expansion, .. } => {
                Ok(Command::ReportSuccess {
                    job: *job,
                    outcome: *outcome,
                    output_context_id: *output_context_id,
                    proposed_expansion: proposed_expansion.clone(),
                })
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
                Ok(Command::AdmitSplice {
                    scope: *scope,
                    source_result_event: *source_result_event,
                    new_revision: *new_revision,
                })
            }
            Fact::SpliceRejected { scope, source_result_event, .. } => Ok(Command::RejectSplice {
                scope: *scope,
                source_result_event: *source_result_event,
            }),
        }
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
            TransitionEffect::UpdatePhase {
                job,
                next_phase,
                deadline_epoch_ms,
                mark_in_doubt,
                mark_cancel_acknowledged,
            } => {
                self.apply_update_phase(
                    event_id,
                    job,
                    next_phase,
                    deadline_epoch_ms,
                    mark_in_doubt,
                    mark_cancel_acknowledged,
                );
            }
            TransitionEffect::RecordRetryEvidence { job, evidence, next_count } => {
                let _ = self.jobs.entry(job).and_modify(|job_state| {
                    let _ = job_state.retry_evidence_events.insert(event_id, evidence);
                    job_state.retry_evidence_count = next_count;
                    job_state.latest_event = event_id;
                });
            }
            TransitionEffect::RetryJob { superseded, mut replacement_record } => {
                let _ = self.jobs.entry(superseded).and_modify(|job_state| {
                    job_state.record.phase = JobPhase::Retried;
                    job_state.latest_event = event_id;
                });
                replacement_record.causal_depth = causal_depth;
                self.insert_fresh_job(event_id, replacement_record);
            }
            TransitionEffect::RequestCancel { job } => {
                let _ = self.jobs.entry(job).and_modify(|job_state| {
                    job_state.record.cancel_requested = true;
                    job_state.cancel_requested_event = Some(event_id);
                    job_state.latest_event = event_id;
                });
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
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "unpacks TransitionEffect::ExitComposite fields directly"
    )]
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

    fn apply_update_phase(
        &mut self,
        event_id: EventId,
        job: JobId,
        next_phase: JobPhase,
        deadline_epoch_ms: Option<EpochMillis>,
        mark_in_doubt: bool,
        mark_cancel_acknowledged: bool,
    ) {
        let _ = self.jobs.entry(job).and_modify(|job_state| {
            job_state.record.phase = next_phase;
            if next_phase == JobPhase::Submitted {
                job_state.record.deadline_epoch_ms = deadline_epoch_ms;
            }
            job_state.latest_event = event_id;
            if mark_in_doubt {
                job_state.in_doubt_event = Some(event_id);
            }
            if mark_cancel_acknowledged {
                job_state.cancel_acknowledged_event = Some(event_id);
            }
        });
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
                phase: JobPhase::Created,
                cancel_requested: false,
                input_tokens: eff.input_tokens,
                causal_depth,
                deadline_epoch_ms: None,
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
        parent_continuation: Option<RevisionId>,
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
                in_doubt_event: None,
                cancel_requested_event: None,
                cancel_acknowledged_event: None,
                retry_evidence_events: BTreeMap::new(),
                retry_evidence_count: RetryEvidenceCount::ZERO,
                late_notifications: SortedEventIds::default(),
                late_notification_count: LateNotificationCount::ZERO,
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
            job_state.record.phase = JobPhase::Succeeded;
            job_state.latest_event = event_id;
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
                SplicePlan::Structural { owner: None, target, spliced } => {
                    let spliced_entry = spliced.spliced_entry();
                    let (next_workflow, _, _, transition_map) = spliced.into_parts();
                    for &new_tr in transition_map.values() {
                        if let Some(tr) = next_workflow.net().transition(new_tr) {
                            drop(
                                scope_state.declared_outputs.insert(new_tr, tr.outputs().to_vec()),
                            );
                        }
                    }
                    scope_state.active_workflow = next_workflow;
                    let _ = scope_state.spliced_targets.insert(target);
                    scope_state.marking.push(spliced_entry, eff.forwarded_token);
                }
                SplicePlan::Structural { owner: Some(cont_rev), target, spliced } => {
                    let spliced_entry = spliced.spliced_entry();
                    let (next_workflow, _, _, transition_map) = spliced.into_parts();
                    for &new_tr in transition_map.values() {
                        if let Some(tr) = next_workflow.net().transition(new_tr) {
                            drop(
                                scope_state.declared_outputs.insert(new_tr, tr.outputs().to_vec()),
                            );
                        }
                        let _ = scope_state.continuation_transitions.insert(new_tr, cont_rev);
                    }
                    if let Some(cont) = scope_state.continuations.get_mut(&cont_rev) {
                        cont.workflow = next_workflow;
                        let _ = cont.spliced_targets.insert(target);
                        cont.marking.push(spliced_entry, eff.forwarded_token);
                    }
                }
                SplicePlan::Isolated { owner, isolated } => {
                    let (cont_wf, target_outputs, _, _) = isolated.into_parts();
                    for tr in cont_wf.net().transitions() {
                        drop(scope_state.declared_outputs.insert(tr.id(), tr.outputs().to_vec()));
                        let _ =
                            scope_state.continuation_transitions.insert(tr.id(), eff.new_revision);
                    }
                    let marking = cont_wf.initial_marking(eff.forwarded_token);
                    drop(scope_state.continuations.insert(
                        eff.new_revision,
                        ContinuationState {
                            workflow: cont_wf,
                            marking,
                            target_owner: owner,
                            target_outputs,
                            spliced_targets: BTreeSet::new(),
                        },
                    ));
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
            | TransitionEffect::RequestCancel { .. }
            | TransitionEffect::RecordLateNotification { .. }
            | TransitionEffect::AdmitSplice(_)
            | TransitionEffect::RejectSplice { .. } => Ok(None),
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
        let Some(job_state) = self.jobs.get(&eff.job) else {
            return Err(KernelError::UnknownJob(eff.job));
        };
        let (derived_ctx, parent_contribs) = self.join_dependency_contexts_with_contributions(
            &job_state.record.input_tokens,
            contexts,
        )?;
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

    /// Return the exact, replay-order-independent count of admitted `Job`s.
    ///
    /// Admitted phases are `Submitted`, `Running`, `InDoubt`, and `CancelObserved`.
    #[must_use]
    pub fn admission_count(&self) -> usize {
        self.state.jobs.values().filter(|j| j.record.phase.is_admitted()).count()
    }

    /// Return all `Job`s currently in `JobPhase::Created` in ascending `JobId` order.
    #[must_use]
    pub fn created_jobs(&self) -> Vec<CreatedJobSummary> {
        self.state
            .jobs
            .values()
            .filter(|j| j.record.phase == JobPhase::Created)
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
                        if job.record.phase.is_open() {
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
        self.state.jobs.get(&job).and_then(|j| j.cancel_requested_event)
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
            s.continuations.iter().map(|(&rev, cont)| (rev, &cont.workflow)).collect()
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
            .and_then(|s| s.continuations.get(&revision))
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

    /// Return the bounded [`RetryEvidenceCount`] recorded for `job`, or `None` if unknown.
    #[inline]
    #[must_use]
    pub fn retry_evidence_count(&self, job: JobId) -> Option<RetryEvidenceCount> {
        self.state.jobs.get(&job).map(|j| j.retry_evidence_count)
    }

    /// Borrow the recorded [`RetrySafetyEvidence`] for `job` at `evidence_event`, if present.
    #[inline]
    #[must_use]
    pub fn retry_evidence(
        &self,
        job: JobId,
        evidence_event: EventId,
    ) -> Option<&'a RetrySafetyEvidence> {
        self.state.jobs.get(&job).and_then(|j| j.retry_evidence_events.get(&evidence_event))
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
            if job.record.phase.is_open() {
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
        if outgoing_ports.is_empty() || !outgoing_ports.iter().all(|port| port.guard().is_some()) {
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
        let (slices, total_len, contribs) = self.collect_dependency_join_slices(tokens, store)?;
        let mut joined = Vec::with_capacity(total_len);
        for slice in slices {
            joined.extend_from_slice(slice);
        }
        let context = Context::try_new(joined).map_err(KernelError::Context)?;
        Ok((context, contribs))
    }
}

fn join_slices_with_verified_contributions<'a, Item: Eq + ContextItemBytes>(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
    store: &'a ContextStore<Item>,
) -> Result<Option<VerifiedSliceJoin<'a, Item>>, KernelError> {
    let mut root_contribs: Vec<&[VerifiedContribution]> = Vec::with_capacity(roots.len());
    for root in roots {
        let Some(contribs) = lineage
            .get(root)
            .and_then(|node| node.verified_contributions.as_ref())
            .filter(|contribs| contribs.is_valid_for(store))
        else {
            return Ok(None);
        };
        root_contribs.push(&contribs.entries);
    }

    let mut seen = BTreeSet::new();
    let mut merged = Vec::new();
    let mut delta_lens = Vec::new();
    for contribs in root_contribs {
        for contrib in contribs {
            if seen.insert(contrib.event_id) {
                delta_lens.push(contrib.delta_end - contrib.delta_start);
                merged.push(contrib.clone());
            }
        }
    }

    let Some(total_len) = checked_provenance_join_len(&delta_lens) else {
        return Err(KernelError::Context(ContextError::LimitExceeded));
    };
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
    let mut ports_by_place: BTreeMap<PlaceId, Vec<(usize, Option<GuardTag>)>> = BTreeMap::new();
    for (port_idx, port) in inputs.iter().enumerate() {
        ports_by_place.entry(port.place()).or_default().push((port_idx, port.guard().copied()));
    }

    let mut chosen = vec![0; inputs.len()];
    for (place, ports) in ports_by_place {
        let tokens = marking.tokens_at(place);
        if ports.len() > tokens.len() {
            return None;
        }

        let mut guard_demand: BTreeMap<GuardTag, usize> = BTreeMap::new();
        for &(_, guard) in &ports {
            if let Some(tag) = guard {
                *guard_demand.entry(tag).or_insert(0) += 1;
            }
        }

        let mut remaining_by_tag: BTreeMap<GuardTag, usize> = BTreeMap::new();
        for token in tokens {
            *remaining_by_tag.entry(*token.tag()).or_insert(0) += 1;
        }

        // Select the lexicographically smallest valid assignment in declared
        // port order while reserving enough matching tokens for remaining
        // guarded ports on this place.
        let mut used = vec![false; tokens.len()];
        for (port_idx, guard) in ports {
            let token_idx = tokens.iter().enumerate().position(|(idx, token)| {
                if used[idx] {
                    return false;
                }
                let tag = *token.tag();
                if let Some(req) = guard {
                    tag == req
                } else {
                    let available = remaining_by_tag.get(&tag).copied().unwrap_or(0);
                    let needed = guard_demand.get(&tag).copied().unwrap_or(0);
                    available > needed
                }
            })?;
            used[token_idx] = true;
            let tag = *tokens[token_idx].tag();
            remaining_by_tag.entry(tag).and_modify(|count| *count -= 1);
            if let Some(req) = guard {
                guard_demand.entry(req).and_modify(|demand| *demand -= 1);
            }
            chosen[port_idx] = token_idx;
        }
    }

    Some(chosen)
}

#[cfg(test)]
mod tests {
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal, Refusal};
    use symbiote_petri::{
        GuardTag, InputPort, Marking, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::{ExecutionState, find_matching_indices};
    use crate::domain::{
        CapabilityId, INITIAL_REVISION_ID, JobId, KernelToken, ROOT_SCOPE_ID, SessionId,
    };
    use crate::protocol::Command;

    #[test]
    fn default_execution_state_is_unstarted_and_empty() {
        let state = ExecutionState::default();
        let view = state.view();
        assert_eq!(view.session_id(), None);
        assert_eq!(view.admission_count(), 0);
        assert_eq!(view.created_jobs(), Vec::new());
        assert_eq!(view.ready_atomic_transitions(), Vec::new());
        assert_eq!(view.ready_composite_entries(), Vec::new());
        assert_eq!(view.ready_composite_exits(), Vec::new());
        assert_eq!(view.pending_expansions(), Vec::new());
        assert_eq!(view.unmatched_guarded_tokens(), Vec::new());
        assert_eq!(view.scope_rollup(), Vec::new());
        assert!(!view.is_root_exited());
        assert!(view.is_all_scopes_drained());
        assert_eq!(view.root_exit_tokens(), Vec::new());
        assert_eq!(view.job(JobId::const_new::<1>()), None);
        assert_eq!(view.scope_revision(ROOT_SCOPE_ID), None);
        assert_eq!(view.highest_revision(), INITIAL_REVISION_ID);
        assert_eq!(view.scope_workflow(ROOT_SCOPE_ID), None);
        assert_eq!(view.scope_marking(ROOT_SCOPE_ID), None);
        assert_eq!(view.scope_output_state(ROOT_SCOPE_ID), None);
        assert_eq!(view.late_notifications(JobId::const_new::<1>()), &[]);
        assert_eq!(
            EventId::try_new(1, 1)
                .ok()
                .map(|eid| view.retry_evidence(JobId::const_new::<1>(), eid)),
            Some(None)
        );
        assert_eq!(view.event_log().len(), 0);
        assert_eq!(state.event_log().len(), 0);
    }

    #[test]
    fn find_matching_indices_backtracks_across_shared_place_ports() {
        let checked =
            EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok()).map(|(e1, e2)| {
                let p1 = PlaceId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let ctx = ContextId::const_new::<1>();
                let mut marking = Marking::empty();
                // Token 0 matches both unguarded port 0 and guarded port 1 (G2).
                // Token 1 matches only unguarded port 0.
                // Port 0 first tries token 0, fails port 1, backtracks to token 1, then port 1 picks token 0.
                marking.push(p1, KernelToken::new(e1, ctx, g2));
                marking.push(p1, KernelToken::new(e2, ctx, g1));

                let inputs =
                    vec![InputPort::dependency(p1, None), InputPort::control(p1, Some(g2))];
                assert_eq!(find_matching_indices(&inputs, &marking), Some(vec![1, 0]));

                let impossible = vec![InputPort::dependency(p1, Some(GuardTag::const_new::<9>()))];
                assert_eq!(find_matching_indices(&impossible, &marking), None);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn find_matching_indices_rejects_twenty_tokens_for_twenty_one_ports_without_backtracking() {
        let p_entry = PlaceId::const_new::<1>();
        let p_exit = PlaceId::const_new::<2>();
        let p_q = PlaceId::const_new::<3>();
        let p_term = PlaceId::const_new::<4>();
        let t_fork = TransitionId::const_new::<1>();
        let t_sink = TransitionId::const_new::<2>();
        let cap = CapabilityId::const_new::<1>();
        let g1 = GuardTag::const_new::<1>();
        let g2 = GuardTag::const_new::<2>();
        let ctx = ContextId::const_new::<1>();

        let mut fork_outputs = vec![p_exit];
        fork_outputs.extend(std::iter::repeat_n(p_q, 20));
        let sink_inputs = vec![InputPort::dependency(p_q, None); 21];

        let wf = Transition::try_atomic(
            t_fork,
            vec![InputPort::dependency(p_entry, None)],
            fork_outputs,
            cap,
        )
        .ok()
        .zip(Transition::try_atomic(t_sink, sink_inputs.clone(), vec![p_term], cap).ok())
        .and_then(|(tr1, tr2)| {
            PetriNet::try_new(vec![p_entry, p_exit, p_q, p_term], vec![tr1, tr2]).ok()
        })
        .and_then(|net| WorkflowNet::try_new(net, p_entry, p_exit, vec![p_term]).ok());

        let events = EventId::try_new(1, 1)
            .ok()
            .zip(EventId::try_new(1, 2).ok())
            .zip(EventId::try_new(1, 3).ok())
            .zip(EventId::try_new(1, 4).ok())
            .zip(EventId::try_new(1, 5).ok());
        let checked = wf.zip(events).map(|(wf, ((((e1, e2), e3), e4), e5))| {
            let mut state = ExecutionState::new();
            let job = JobId::const_new::<1>();
            assert!(
                state
                    .apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ))
                    .is_ok()
            );
            assert!(
                state
                    .apply(Proposal::new(
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: t_fork,
                            selected_indices: vec![0],
                        },
                    ))
                    .is_ok()
            );
            assert!(
                state
                    .apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None }))
                    .is_ok()
            );
            assert!(state.apply(Proposal::new(e4, Command::MarkRunning { job })).is_ok());
            assert!(
                state
                    .apply(Proposal::new(
                        e5,
                        Command::ReportSuccess {
                            job,
                            outcome: g1,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        },
                    ))
                    .is_ok()
            );

            // 20 tokens on p_q vs 21 unguarded inputs on t_sink must reject immediately.
            let view = state.view();
            assert_eq!(view.ready_atomic_transitions(), Vec::new());
            assert_eq!(view.scope_rollup().len(), 1);
            let marking_checked = view.scope_marking(ROOT_SCOPE_ID).map(|marking| {
                assert_eq!(marking.count_at(p_q), 20);
                assert_eq!(find_matching_indices(&sink_inputs, marking), None);

                // 20 tokens of G1 vs 19 unguarded + 1 guarded G2 must also reject immediately.
                let mut guarded_miss = vec![InputPort::dependency(p_q, None); 19];
                guarded_miss.push(InputPort::control(p_q, Some(g2)));
                assert_eq!(find_matching_indices(&guarded_miss, marking), None);
            });
            assert_eq!(marking_checked, Some(()));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn witnessed_transition_accessors_and_event_capacity_enforcement() {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let cap = CapabilityId::const_new::<1>();
        let wf = Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
        let e1 = EventId::try_new(1, 1).ok();
        let e2 = EventId::try_new(1, 2).ok();
        let checked = wf.zip(e1.zip(e2)).map(|(wf, (e1, e2))| {
            let mut state = ExecutionState::with_max_events(1);
            let cmd = Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ContextId::const_new::<1>(),
                entry_outcome: GuardTag::const_new::<1>(),
                run_salt: None,
            };
            let witnessed = state.validate_command(e1, cmd.clone()).ok();
            assert_eq!(witnessed.as_ref().map(super::WitnessedTransition::event_id), Some(e1));
            assert!(
                witnessed.as_ref().is_some_and(|w| matches!(
                    w.fact(),
                    crate::protocol::Fact::SessionStarted { .. }
                ))
            );

            assert!(state.apply(Proposal::new(e1, cmd)).is_ok());
            // Second event exceeds max_events = 1 and is refused without mutating state.
            let create = Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: JobId::const_new::<1>(),
                transition: t1,
                selected_indices: vec![0],
            };
            assert_eq!(state.apply(Proposal::new(e2, create)), Err(Refusal::CapacityExceeded));
            assert_eq!(state.view().job(JobId::const_new::<1>()), None);
            assert_eq!(state.view().scope_revision(ROOT_SCOPE_ID), Some(INITIAL_REVISION_ID));
            assert!(state.view().scope_marking(ROOT_SCOPE_ID).is_some());

            // Replay with explicit max_events preserves capacity and still refuses e2.
            let replayed = ExecutionState::replay_with_max_events(state.event_log().accepted(), 1);
            assert_eq!(replayed.as_ref().map(|s| s.event_log().max_events()), Ok(1));
            assert_eq!(
                replayed.map(|mut restored_state| {
                    restored_state.apply(Proposal::new(
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ))
                }),
                Ok(Err(Refusal::CapacityExceeded))
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn single_dependency_context_id_classifies_zero_single_same_and_distinct_ports() {
        use symbiote_petri::PortKind;

        let checked = EventId::try_new(1, 1).ok().map(|e1| {
            let c1 = ContextId::const_new::<1>();
            let c2 = ContextId::const_new::<2>();
            let g1 = GuardTag::const_new::<1>();
            let t1 = KernelToken::new(e1, c1, g1);
            let t2 = KernelToken::new(e1, c2, g1);

            assert_eq!(super::single_dependency_context_id(&[(PortKind::Control, t1)]), None);
            assert_eq!(
                super::single_dependency_context_id(&[
                    (PortKind::Control, t2),
                    (PortKind::Dependency, t1),
                ]),
                Some(c1)
            );
            assert_eq!(
                super::single_dependency_context_id(&[
                    (PortKind::Dependency, t1),
                    (PortKind::Dependency, t1),
                ]),
                Some(c1)
            );
            assert_eq!(
                super::single_dependency_context_id(&[
                    (PortKind::Dependency, t1),
                    (PortKind::Dependency, t2),
                ]),
                None
            );
            assert!(!super::has_distinct_dependency_contexts(&[(PortKind::Control, t1)]));
            assert!(!super::has_distinct_dependency_contexts(&[(PortKind::Dependency, t1)]));
            assert!(!super::has_distinct_dependency_contexts(&[
                (PortKind::Dependency, t1),
                (PortKind::Dependency, t1),
            ]));
            assert!(super::has_distinct_dependency_contexts(&[
                (PortKind::Dependency, t1),
                (PortKind::Dependency, t2),
            ]));
        });
        assert_eq!(checked, Some(()));
    }

    pub(super) mod execution_state {
        use super::*;
        use crate::protocol::KernelError;

        mod apply_with_persist {
            use symbiote_event_log::Accepted;

            use super::*;
            use crate::protocol::Fact;

            fn single_atomic_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            #[test]
            fn submit_job_records_and_replays_durable_deadline_epoch_ms() {
                let checked = single_atomic_workflow().map(|net| {
                    let mut state = ExecutionState::new();
                    let session = SessionId::const_new::<1>();
                    let job = JobId::const_new::<1>();
                    let deadline = crate::EpochMillis::from_millis(1_700_000_010_000);
                    let e1 = EventId::try_new(1, 1).ok()?;
                    let e2 = EventId::try_new(1, 2).ok()?;
                    let e3 = EventId::try_new(1, 3).ok()?;

                    drop(
                        state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session,
                                    workflow: net,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(state.view().job(job).and_then(|rec| rec.deadline_epoch_ms), None);

                    let submitted = state
                        .apply(Proposal::new(
                            e3,
                            Command::SubmitJob { job, deadline_epoch_ms: Some(deadline) },
                        ))
                        .ok()?;
                    assert!(matches!(
                        submitted.payload(),
                        Fact::JobSubmitted { deadline_epoch_ms: Some(d), .. } if *d == deadline
                    ));
                    assert_eq!(
                        state.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                        Some(deadline)
                    );

                    let replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    assert_eq!(
                        replayed.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                        Some(deadline)
                    );
                    Some(())
                });
                assert_eq!(checked.flatten(), Some(()));
            }

            #[derive(Default)]
            struct StubPersist {
                accept_err: Option<&'static str>,
                reject_err: Option<&'static str>,
                accepted: Vec<EventId>,
                rejected: Vec<(EventId, Refusal<KernelError>)>,
            }

            impl StubPersist {
                fn apply_cmd(
                    &mut self,
                    state: &mut ExecutionState,
                    id: EventId,
                    cmd: Command,
                ) -> Result<Result<Accepted<Fact>, Refusal<KernelError>>, &'static str>
                {
                    state.apply_with_persist(Proposal::new(id, cmd), |decision| match decision {
                        Ok(acc) => {
                            if let Some(err) = self.accept_err {
                                return Err(err);
                            }
                            self.accepted.push(acc.id());
                            Ok(())
                        }
                        Err((rej_id, refusal)) => {
                            if let Some(err) = self.reject_err {
                                return Err(err);
                            }
                            self.rejected.push((rej_id, refusal.clone()));
                            Ok(())
                        }
                    })
                }
            }

            #[test]
            fn leaves_state_unchanged_when_accept_persistence_fails() {
                let checked = single_atomic_workflow()
                    .zip(EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok()))
                    .map(|(wf, (e1, e2))| {
                        let mut state = ExecutionState::new();
                        let mut persist = StubPersist {
                            accept_err: Some("store down"),
                            ..StubPersist::default()
                        };
                        let start_cmd = Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        };
                        let before_start = state.clone();
                        assert_eq!(
                            persist.apply_cmd(&mut state, e1, start_cmd.clone()),
                            Err("store down")
                        );
                        assert_eq!(state, before_start);
                        assert_eq!(state.view().session_id(), None);

                        persist.accept_err = None;
                        assert!(matches!(persist.apply_cmd(&mut state, e1, start_cmd), Ok(Ok(_))));
                        assert_eq!(persist.accepted, vec![e1]);
                        assert_eq!(state.view().session_id(), Some(SessionId::const_new::<1>()));

                        // Mid-session failure leaves marking and job table unchanged.
                        persist.accept_err = Some("mid-session store down");
                        let before_create = state.clone();
                        assert_eq!(
                            persist.apply_cmd(
                                &mut state,
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<1>(),
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            ),
                            Err("mid-session store down")
                        );
                        assert_eq!(state, before_create);
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn leaves_state_unchanged_on_domain_and_duplicate_reject_errors() {
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked = single_atomic_workflow().zip(events).map(|(wf, (e1, e2))| {
                    let mut state = ExecutionState::new();
                    let mut persist =
                        StubPersist { reject_err: Some("reject down"), ..StubPersist::default() };
                    let before_domain = state.clone();
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e1,
                            Command::SubmitJob {
                                job: JobId::const_new::<1>(),
                                deadline_epoch_ms: None
                            },
                        ),
                        Err("reject down")
                    );
                    assert_eq!(state, before_domain);

                    assert!(
                        persist
                            .apply_cmd(
                                &mut state,
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            )
                            .is_ok()
                    );

                    // RepeatedAcceptedId must not invoke persist even when persist would fail.
                    let before_dup = state.clone();
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e1,
                            Command::SubmitJob {
                                job: JobId::const_new::<1>(),
                                deadline_epoch_ms: None
                            },
                        ),
                        Ok(Err(Refusal::RepeatedAcceptedId(e1)))
                    );
                    assert_eq!(state, before_dup);
                    assert_eq!(persist.rejected.len(), 0);

                    // Domain refusal with Ok hook records e2; RepeatedRejectedId must not invoke persist.
                    persist.reject_err = None;
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e2,
                            Command::SubmitJob {
                                job: JobId::const_new::<99>(),
                                deadline_epoch_ms: None
                            },
                        ),
                        Ok(Err(Refusal::DomainRejected(KernelError::UnknownJob(
                            JobId::const_new::<99>()
                        ))))
                    );
                    assert_eq!(persist.rejected.len(), 1);
                    persist.reject_err = Some("dup rej down");
                    let before_dup_rej = state.clone();
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e2,
                            Command::SubmitJob {
                                job: JobId::const_new::<99>(),
                                deadline_epoch_ms: None
                            },
                        ),
                        Ok(Err(Refusal::RepeatedRejectedId(e2)))
                    );
                    assert_eq!(state, before_dup_rej);
                    assert_eq!(persist.rejected.len(), 1);
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn refuses_capacity_exceeded_before_persisting_domain_rejection_at_rejected_cap() {
                let checked = (|| -> Option<()> {
                    let mut state = ExecutionState::with_max_events(1);
                    let mut persist = StubPersist::default();
                    let e1 = EventId::try_new(1, 1).ok()?;
                    let e2 = EventId::try_new(1, 2).ok()?;
                    // First domain rejection fills max_rejected (= 1).
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e1,
                            Command::SubmitJob {
                                job: JobId::const_new::<99>(),
                                deadline_epoch_ms: None,
                            },
                        ),
                        Ok(Err(Refusal::DomainRejected(KernelError::SessionNotStarted)))
                    );
                    assert_eq!(persist.rejected.len(), 1);
                    assert_eq!(state.event_log().rejected().len(), 1);

                    // Second domain rejection at cap fails closed with CapacityExceeded
                    // without invoking persist or diverging from EventLog.
                    persist.reject_err = Some("must not invoke persist at rejected cap");
                    let before = state.clone();
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e2,
                            Command::SubmitJob {
                                job: JobId::const_new::<99>(),
                                deadline_epoch_ms: None,
                            },
                        ),
                        Ok(Err(Refusal::CapacityExceeded))
                    );
                    assert_eq!(state, before);
                    assert_eq!(persist.rejected.len(), 1);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn leaves_state_unchanged_on_causal_reject_errors() {
                let events = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok());
                let checked = single_atomic_workflow().zip(events).map(|(wf, ((e1, e2), e3))| {
                    let mut state = ExecutionState::with_max_events(1);
                    let mut persist = StubPersist::default();
                    assert!(
                        persist
                            .apply_cmd(
                                &mut state,
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            )
                            .is_ok()
                    );

                    let create_cmd = Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    };
                    persist.reject_err = Some("cap down");
                    let before_cap = state.clone();
                    assert_eq!(
                        persist.apply_cmd(&mut state, e2, create_cmd.clone()),
                        Err("cap down")
                    );
                    assert_eq!(state, before_cap);

                    persist.reject_err = None;
                    assert_eq!(
                        persist.apply_cmd(&mut state, e3, create_cmd),
                        Ok(Err(Refusal::CapacityExceeded))
                    );
                    assert!(state.event_log().contains_rejected(e3));
                });
                assert_eq!(checked, Some(()));
            }
        }

        pub(in crate::state) mod apply_with_contexts {
            use std::hash::Hash;

            use symbiote_context::{
                Context, ContextError, ContextItemBytes, ContextStore, MAX_CONTEXT_ITEMS,
            };
            use symbiote_petri::PortKind;

            use super::*;
            use crate::domain::ScopeInstanceId;
            use crate::protocol::Fact;

            fn child_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            fn control_only_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let child = child_atomic_wf()?;
                Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::control(p1, None)],
                    vec![p2],
                    child,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            fn two_branch_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let child = child_atomic_wf()?;
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let t3 = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let t4 = Transition::try_composite(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p6],
                    child,
                )
                .ok()?;
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                    .ok()
                    .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
            }

            fn run_atomic_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
                state: &mut ExecutionState,
                contexts: &ContextStore<Item>,
                seq: &mut u64,
                job: JobId,
                transition: TransitionId,
                output_context_id: ContextId,
            ) -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let cmds = [
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition,
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job, deadline_epoch_ms: None },
                    Command::MarkRunning { job },
                    Command::ReportSuccess {
                        job,
                        outcome: tag,
                        output_context_id,
                        proposed_expansion: None,
                    },
                ];
                for cmd in cmds {
                    *seq += 1;
                    let eid = EventId::try_new(1, *seq).ok()?;
                    drop(state.apply_with_contexts(Proposal::new(eid, cmd), contexts).ok()?);
                }
                Some(())
            }

            fn setup_two_branch_ready<Item: Clone + Eq + Hash + ContextItemBytes>(
                wf: WorkflowNet<CapabilityId, GuardTag>,
                store: &ContextStore<Item>,
                seed: ContextId,
                left: ContextId,
                right: ContextId,
            ) -> Option<(ExecutionState, u64)> {
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: seed,
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ),
                            store,
                        )
                        .ok()?,
                );
                run_atomic_with_contexts(
                    &mut state,
                    store,
                    &mut seq,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    seed,
                )?;
                run_atomic_with_contexts(
                    &mut state,
                    store,
                    &mut seq,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    left,
                )?;
                run_atomic_with_contexts(
                    &mut state,
                    store,
                    &mut seq,
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<3>(),
                    right,
                )?;
                Some((state, seq))
            }

            #[test]
            fn validates_zero_port_composite_and_start_contexts() {
                let tag = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let seed_ctx = Context::try_new(vec![7]).ok().and_then(|c| store.intern(c).ok());
                let checked = control_only_composite_wf().zip(seed_ctx).and_then(|(wf, seed_id)| {
                    let mut state = ExecutionState::new();
                    let missing = ContextId::const_new::<99>();
                    let enter_cmd = |ctx| Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope: ScopeInstanceId::const_new::<2>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: ctx,
                    };
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 1).ok()?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf.clone(),
                                    initial_context_id: missing,
                                    entry_outcome: tag, run_salt: None,
                                },
                            ),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                    );
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, 2).ok()?,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: seed_id,
                                        entry_outcome: tag, run_salt: None,
                                    },
                                ),
                                &store,
                            )
                            .ok()?,
                    );
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(EventId::try_new(1, 3).ok()?, enter_cmd(missing)),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                    );
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(EventId::try_new(1, 4).ok()?, enter_cmd(seed_id)),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
                            expected: None,
                            supplied: seed_id,
                        }))
                    );
                    let empty_id = store.intern(Context::empty()).ok()?;
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(EventId::try_new(1, 5).ok()?, enter_cmd(seed_id)),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
                            expected: Some(empty_id),
                            supplied: seed_id,
                        }))
                    );
                    let entered = state
                        .apply_with_contexts(
                            Proposal::new(EventId::try_new(1, 6).ok()?, enter_cmd(empty_id)),
                            &store,
                        )
                        .ok()?;
                    assert!(matches!(
                        entered.payload(),
                        Fact::CompositeEntered { entry_context_id, .. } if *entry_context_id == empty_id
                    ));
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn validates_report_success_output_context() {
                let tag = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let seed_ctx = Context::try_new(vec![7]).ok().and_then(|c| store.intern(c).ok());
                let checked = child_atomic_wf().zip(seed_ctx).and_then(|(wf, seed_id)| {
                    let mut state = ExecutionState::new();
                    let missing = ContextId::const_new::<99>();
                    let job = JobId::const_new::<1>();
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: seed_id,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ),
                        (3, Command::SubmitJob { job, deadline_epoch_ms: None }),
                        (4, Command::MarkRunning { job }),
                    ] {
                        drop(
                            state
                                .apply_with_contexts(
                                    Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                    &store,
                                )
                                .ok()?,
                        );
                    }
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 5).ok()?,
                                Command::ReportSuccess {
                                    job,
                                    outcome: tag,
                                    output_context_id: missing,
                                    proposed_expansion: None,
                                },
                            ),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                    );
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, 6).ok()?,
                                    Command::ReportSuccess {
                                        job,
                                        outcome: tag,
                                        output_context_id: seed_id,
                                        proposed_expansion: None,
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn validates_multi_port_enter_and_reject_admissible_composite() {
                let mut store = ContextStore::<usize>::new();
                let seed_id = store.intern(Context::try_new(vec![1]).ok().unwrap_or_default()).ok();
                let left_id =
                    store.intern(Context::try_new(vec![1, 2]).ok().unwrap_or_default()).ok();
                let right_id =
                    store.intern(Context::try_new(vec![1, 3]).ok().unwrap_or_default()).ok();
                let joined_id =
                    store.intern(Context::try_new(vec![1, 2, 3]).ok().unwrap_or_default()).ok();
                let unrelated_id =
                    store.intern(Context::try_new(vec![99]).ok().unwrap_or_default()).ok();
                let checked = two_branch_composite_wf()
                    .zip(seed_id.zip(left_id).zip(right_id.zip(joined_id)).zip(unrelated_id))
                    .and_then(|(wf, (((seed, left), (right, joined)), unrelated))| {
                        let (mut state, mut seq) =
                            setup_two_branch_ready(wf, &store, seed, left, right)?;
                        let reject_cmd = Command::RejectCompositeEntry {
                            parent_scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<4>(),
                            selected_indices: vec![0, 0],
                            reason: crate::CompositeEntryRejectionReason::ContextLimitExceeded,
                        };
                        seq += 1;
                        assert_eq!(
                            state.apply_with_contexts(
                                Proposal::new(EventId::try_new(1, seq).ok()?, reject_cmd.clone()),
                                &store,
                            ),
                            Err(Refusal::DomainRejected(
                                KernelError::CompositeEntryStillAdmissible {
                                    scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                }
                            ))
                        );
                        seq += 1;
                        assert_eq!(
                            state.apply_with_contexts(
                                Proposal::new(EventId::try_new(1, seq).ok()?, reject_cmd),
                                &ContextStore::<usize>::new(),
                            ),
                            Err(Refusal::DomainRejected(KernelError::MissingContext(left)))
                        );
                        seq += 1;
                        assert_eq!(
                            state.apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, seq).ok()?,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope: ScopeInstanceId::const_new::<2>(),
                                        transition: TransitionId::const_new::<4>(),
                                        selected_indices: vec![0, 0],
                                        entry_context_id: unrelated,
                                    },
                                ),
                                &store,
                            ),
                            Err(Refusal::DomainRejected(
                                KernelError::CompositeEntryContextMismatch {
                                    expected: Some(joined),
                                    supplied: unrelated,
                                }
                            ))
                        );
                        seq += 1;
                        assert!(
                            state
                                .apply_with_contexts(
                                    Proposal::new(
                                        EventId::try_new(1, seq).ok()?,
                                        Command::EnterComposite {
                                            parent_scope: ROOT_SCOPE_ID,
                                            child_scope: ScopeInstanceId::const_new::<2>(),
                                            transition: TransitionId::const_new::<4>(),
                                            selected_indices: vec![0, 0],
                                            entry_context_id: joined,
                                        },
                                    ),
                                    &store,
                                )
                                .is_ok()
                        );
                        assert_ne!(PortKind::Dependency, PortKind::Control);
                        Some(())
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_overflowing_enter_and_accepts_reject_composite_entry() {
                let mut ov_store = ContextStore::<usize>::new();
                let ov_seed = ov_store.intern(Context::empty()).ok();
                let big_left =
                    Context::try_new((0..200).collect()).ok().and_then(|c| ov_store.intern(c).ok());
                let big_right = Context::try_new((200..(200 + MAX_CONTEXT_ITEMS - 100)).collect())
                    .ok()
                    .and_then(|c| ov_store.intern(c).ok());
                let checked = two_branch_composite_wf()
                    .zip(ov_seed.zip(big_left).zip(big_right))
                    .and_then(|(wf, ((seed, left), right))| {
                        let (mut ov_state, mut ov_seq) =
                            setup_two_branch_ready(wf, &ov_store, seed, left, right)?;
                        ov_seq += 1;
                        assert_eq!(
                            ov_state.apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, ov_seq).ok()?,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope: ScopeInstanceId::const_new::<2>(),
                                        transition: TransitionId::const_new::<4>(),
                                        selected_indices: vec![0, 0],
                                        entry_context_id: seed,
                                    },
                                ),
                                &ov_store,
                            ),
                            Err(Refusal::DomainRejected(KernelError::Context(
                                ContextError::LimitExceeded
                            )))
                        );
                        ov_seq += 1;
                        assert!(
                            ov_state
                                .apply_with_contexts(
                                    Proposal::new(
                                        EventId::try_new(1, ov_seq).ok()?,
                                        Command::RejectCompositeEntry {
                                            parent_scope: ROOT_SCOPE_ID,
                                            transition: TransitionId::const_new::<4>(),
                                            selected_indices: vec![0, 0],
                                            reason: crate::CompositeEntryRejectionReason::ContextLimitExceeded,
                                        },
                                    ),
                                    &ov_store,
                                )
                                .is_ok()
                        );
                        Some(())
                    });
                assert_eq!(checked, Some(()));
            }

            fn single_dep_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            #[test]
            fn rejects_non_monotonic_job_output_and_accepts_prefix_extensions() {
                let tag = GuardTag::const_new::<1>();
                let job = JobId::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let seed = Context::try_new(vec![10, 20]).ok().and_then(|c| store.intern(c).ok());
                let empty = store.intern(Context::empty()).ok();
                let truncated = Context::try_new(vec![10]).ok().and_then(|c| store.intern(c).ok());
                let unrelated = Context::try_new(vec![99]).ok().and_then(|c| store.intern(c).ok());
                let extended =
                    Context::try_new(vec![10, 20, 30]).ok().and_then(|c| store.intern(c).ok());
                let checked = single_dep_atomic_wf()
                    .zip(seed.zip(empty).zip(truncated).zip(unrelated).zip(extended))
                    .and_then(|(wf, ((((seed, empty), truncated), unrelated), extended))| {
                        let mut state = ExecutionState::new();
                        let mut seq = 1u64;
                        for cmd in [
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: seed,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                            Command::SubmitJob { job, deadline_epoch_ms: None },
                            Command::MarkRunning { job },
                        ] {
                            let eid = EventId::try_new(1, seq).ok()?;
                            drop(state.apply_with_contexts(Proposal::new(eid, cmd), &store).ok()?);
                            seq += 1;
                        }
                        let report = |ctx| Command::ReportSuccess {
                            job,
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        };
                        for bad_ctx in [empty, truncated, unrelated] {
                            let eid = EventId::try_new(1, seq).ok()?;
                            assert_eq!(
                                state.apply_with_contexts(
                                    Proposal::new(eid, report(bad_ctx)),
                                    &store
                                ),
                                Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
                                    job,
                                    output_context_id: bad_ctx,
                                }))
                            );
                            seq += 1;
                        }
                        let eid = EventId::try_new(1, seq).ok()?;
                        let mut same_delta = state.clone();
                        assert!(
                            same_delta
                                .apply_with_contexts(Proposal::new(eid, report(seed)), &store)
                                .is_ok()
                        );
                        assert!(
                            state
                                .apply_with_contexts(Proposal::new(eid, report(extended)), &store)
                                .is_ok()
                        );
                        Some(())
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_job_success_when_input_join_exceeds_limit() {
                let tag = GuardTag::const_new::<1>();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p5],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                        vec![p6],
                        CapabilityId::const_new::<4>(),
                    )
                    .ok(),
                )
                .and_then(|(((t1, t2), t3), t4)| {
                    PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                        .ok()
                        .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
                });
                let mut store = ContextStore::<usize>::new();
                let seed = store.intern(Context::empty()).ok();
                let left =
                    Context::try_new((0..200).collect()).ok().and_then(|c| store.intern(c).ok());
                let right = Context::try_new((200..(200 + MAX_CONTEXT_ITEMS - 100)).collect())
                    .ok()
                    .and_then(|c| store.intern(c).ok());
                let checked =
                    wf.zip(seed.zip(left).zip(right)).and_then(|(wf, ((seed, left), right))| {
                        let (mut state, mut seq) =
                            setup_two_branch_ready(wf, &store, seed, left, right)?;
                        let join_job = JobId::const_new::<4>();
                        for cmd in [
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: join_job,
                                transition: TransitionId::const_new::<4>(),
                                selected_indices: vec![0, 0],
                            },
                            Command::SubmitJob { job: join_job, deadline_epoch_ms: None },
                            Command::MarkRunning { job: join_job },
                        ] {
                            seq += 1;
                            drop(
                                state
                                    .apply_with_contexts(
                                        Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                        &store,
                                    )
                                    .ok()?,
                            );
                        }
                        seq += 1;
                        assert_eq!(
                            state.apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, seq).ok()?,
                                    Command::ReportSuccess {
                                        job: join_job,
                                        outcome: tag,
                                        output_context_id: left,
                                        proposed_expansion: None,
                                    },
                                ),
                                &store,
                            ),
                            Err(Refusal::DomainRejected(KernelError::Context(
                                ContextError::LimitExceeded
                            )))
                        );
                        Some(())
                    });
                assert_eq!(checked, Some(()));
            }

            fn build_two_branch_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p_entry = PlaceId::const_new::<1>();
                let p_left = PlaceId::const_new::<2>();
                let p_right = PlaceId::const_new::<3>();
                let p_left_done = PlaceId::const_new::<4>();
                let p_right_done = PlaceId::const_new::<5>();
                let p_exit = PlaceId::const_new::<6>();
                WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p_entry, p_left, p_right, p_left_done, p_right_done, p_exit],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p_entry, None)],
                                vec![p_left, p_right],
                                CapabilityId::const_new::<1>(),
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p_left, None)],
                                vec![p_left_done],
                                CapabilityId::const_new::<2>(),
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p_right, None)],
                                vec![p_right_done],
                                CapabilityId::const_new::<3>(),
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<4>(),
                                vec![
                                    InputPort::dependency(p_left_done, None),
                                    InputPort::dependency(p_right_done, None),
                                ],
                                vec![p_exit],
                                CapabilityId::const_new::<4>(),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p_entry,
                    p_exit,
                    Vec::new(),
                )
                .ok()
            }

            pub(in crate::state) fn build_two_branch_join_state<
                Item: Clone + Eq + Hash + ContextItemBytes,
            >(
                store: &ContextStore<Item>,
                c1: ContextId,
                c2: ContextId,
            ) -> Option<ExecutionState> {
                let tag = GuardTag::const_new::<1>();
                let wf = build_two_branch_join_workflow()?;

                let mut state = ExecutionState::new();
                let cmds = [
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: c1,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<1>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: c1,
                        proposed_expansion: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<2>(),
                        transition: TransitionId::const_new::<2>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<2>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<2>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<2>(),
                        outcome: tag,
                        output_context_id: c2,
                        proposed_expansion: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<3>(),
                        transition: TransitionId::const_new::<3>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<3>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<3>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<3>(),
                        outcome: tag,
                        output_context_id: c2,
                        proposed_expansion: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<4>(),
                        transition: TransitionId::const_new::<4>(),
                        selected_indices: vec![0, 0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<4>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<4>() },
                ];
                for (seq, cmd) in (1u64..).zip(cmds) {
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                store,
                            )
                            .ok()?,
                    );
                }
                Some(state)
            }

            #[test]
            fn rejects_swapped_and_partial_stores_confluently_with_checked_replay() {
                let checked = (|| -> Option<()> {
                    let tag = GuardTag::const_new::<1>();
                    let c1 = ContextId::const_new::<1>();
                    let c2 = ContextId::const_new::<2>();
                    let c3 = ContextId::const_new::<3>();

                    let run_to_join = |store: &ContextStore<&'static str>| {
                        build_two_branch_join_state(store, c1, c2)
                    };

                    // 1. Swapped replacement store counterexample:
                    //    orig: {1: [r], 2: [r, x]}
                    //    repl: {1: [r], 2: [r, x, y], 3: [r, x, x]}
                    let orig_store = ContextStore::from_entries([
                        (c1, Context::try_new(vec!["r"]).ok()?),
                        (c2, Context::try_new(vec!["r", "x"]).ok()?),
                    ])
                    .ok()?;
                    let repl_store = ContextStore::from_entries([
                        (c1, Context::try_new(vec!["r"]).ok()?),
                        (c2, Context::try_new(vec!["r", "x", "y"]).ok()?),
                        (c3, Context::try_new(vec!["r", "x", "x"]).ok()?),
                    ])
                    .ok()?;

                    let mut orig_state = run_to_join(&orig_store)?;
                    let mut repl_replayed = ExecutionState::replay_with_contexts(
                        orig_state.event_log().accepted(),
                        &repl_store,
                    )
                    .ok()?;
                    let success_cmd = Command::ReportSuccess {
                        job: JobId::const_new::<4>(),
                        outcome: tag,
                        output_context_id: c3,
                        proposed_expansion: None,
                    };
                    let res_orig = orig_state.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, 17).ok()?, success_cmd.clone()),
                        &repl_store,
                    );
                    let res_repl = repl_replayed.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, 17).ok()?, success_cmd),
                        &repl_store,
                    );
                    assert_eq!(
                        res_orig,
                        Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
                            job: JobId::const_new::<4>(),
                            output_context_id: c3,
                        }))
                    );
                    assert_eq!(res_orig, res_repl);

                    // 2. Empty-seed missing-ancestor counterexample:
                    //    empty_seed_store: {1: [], 2: ["same"]}
                    //    partial_store:    {2: ["same"]} (missing ancestor 1)
                    let empty_seed_store = ContextStore::from_entries([
                        (c1, Context::empty()),
                        (c2, Context::try_new(vec!["same"]).ok()?),
                    ])
                    .ok()?;
                    let partial_store =
                        ContextStore::from_entries([(c2, Context::try_new(vec!["same"]).ok()?)])
                            .ok()?;
                    let empty_seed_state = run_to_join(&empty_seed_store)?;
                    let unchecked_state =
                        ExecutionState::replay(empty_seed_state.event_log().accepted()).ok()?;
                    assert_eq!(
                        empty_seed_state
                            .derive_effective_input(JobId::const_new::<4>(), &partial_store),
                        Err(KernelError::MissingContext(c1))
                    );
                    assert_eq!(
                        empty_seed_state
                            .derive_effective_input(JobId::const_new::<4>(), &partial_store),
                        unchecked_state
                            .derive_effective_input(JobId::const_new::<4>(), &partial_store)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod apply_with_contexts_and_persist {
            use symbiote_context::{Context, ContextStore};

            use super::*;

            fn single_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            #[test]
            fn rolls_back_on_persist_error_and_skips_persist_on_repeat_ids() {
                let mut store = ContextStore::<u32>::new();
                let ctx = store.intern(Context::empty()).ok();
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked =
                    single_atomic_wf().zip(ctx).zip(events).map(|((wf, ctx), (e1, e2))| {
                        let mut state = ExecutionState::new();
                        let missing = ContextId::const_new::<99>();
                        let bad_start = Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf.clone(),
                            initial_context_id: missing,
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        };
                        let before = state.clone();
                        assert_eq!(
                            state.apply_with_contexts_and_persist(
                                Proposal::new(e1, bad_start.clone()),
                                &store,
                                |_| Err("store down"),
                            ),
                            Err("store down")
                        );
                        assert_eq!(state, before);
                        assert_eq!(
                            state.apply_with_contexts_and_persist(
                                Proposal::new(e1, bad_start.clone()),
                                &store,
                                |_| Ok::<(), &'static str>(()),
                            ),
                            Ok(Err(Refusal::DomainRejected(KernelError::MissingContext(missing))))
                        );
                        assert_eq!(
                            state.apply_with_contexts_and_persist(
                                Proposal::new(e1, bad_start),
                                &store,
                                |_| Err("must skip"),
                            ),
                            Ok(Err(Refusal::RepeatedRejectedId(e1)))
                        );

                        let good_start = Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        };
                        let before_good = state.clone();
                        assert_eq!(
                            state.apply_with_contexts_and_persist(
                                Proposal::new(e2, good_start.clone()),
                                &store,
                                |_| Err("accept down"),
                            ),
                            Err("accept down")
                        );
                        assert_eq!(state, before_good);
                        assert!(matches!(
                            state.apply_with_contexts_and_persist(
                                Proposal::new(e2, good_start.clone()),
                                &store,
                                |_| Ok::<(), &'static str>(()),
                            ),
                            Ok(Ok(_))
                        ));
                        assert_eq!(
                            state.apply_with_contexts_and_persist(
                                Proposal::new(e2, good_start),
                                &store,
                                |_| Err("must skip"),
                            ),
                            Ok(Err(Refusal::RepeatedAcceptedId(e2)))
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod replay_with_contexts {
            use symbiote_context::{Context, ContextStore};

            use super::*;
            use crate::domain::ScopeInstanceId;

            fn control_only_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let child = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::control(p1, None)],
                    vec![p2],
                    child,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            #[test]
            fn reproduces_valid_zero_port_history_and_rejects_forged_entry() {
                let tag = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let seed = Context::try_new(vec![5]).ok().and_then(|c| store.intern(c).ok());
                let empty = store.intern(Context::empty()).ok();
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked = control_only_wf().zip(seed.zip(empty)).zip(events).map(
                    |((wf, (seed, empty)), (e1, e2))| {
                        let start = Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: seed,
                            entry_outcome: tag,
                            run_salt: None,
                        };
                        let enter = |ctx| Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        };
                        let mut valid = ExecutionState::new();
                        assert!(
                            valid
                                .apply_with_contexts(Proposal::new(e1, start.clone()), &store)
                                .is_ok()
                        );
                        assert!(
                            valid
                                .apply_with_contexts(Proposal::new(e2, enter(empty)), &store)
                                .is_ok()
                        );
                        assert_eq!(
                            ExecutionState::replay_with_contexts(
                                valid.event_log().accepted(),
                                &store
                            ),
                            Ok(valid)
                        );

                        let mut forged = ExecutionState::new();
                        assert!(forged.apply(Proposal::new(e1, start)).is_ok());
                        assert!(forged.apply(Proposal::new(e2, enter(seed))).is_ok());
                        assert_eq!(
                            ExecutionState::replay_with_contexts(
                                forged.event_log().accepted(),
                                &store
                            ),
                            Err(KernelError::CompositeEntryContextMismatch {
                                expected: Some(empty),
                                supplied: seed,
                            })
                        );
                    },
                );
                assert_eq!(checked, Some(()));
            }

            fn two_branch_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let child = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let t3 = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?;
                let t4 = Transition::try_composite(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p6],
                    child,
                )
                .ok()?;
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                    .ok()
                    .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
            }

            #[test]
            fn rejects_admissible_composite_entry_rejected_fact() {
                let tag = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let seed = Context::try_new(vec![1]).ok().and_then(|c| store.intern(c).ok());
                let left = Context::try_new(vec![1, 2]).ok().and_then(|c| store.intern(c).ok());
                let right = Context::try_new(vec![1, 3]).ok().and_then(|c| store.intern(c).ok());
                let checked = two_branch_wf().zip(seed.zip(left).zip(right)).and_then(
                    |(wf, ((seed, left), right))| {
                        let mut bogus = ExecutionState::new();
                        let mut seq = 1u64;
                        drop(
                            bogus
                                .apply(Proposal::new(
                                    EventId::try_new(1, seq).ok()?,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: seed,
                                        entry_outcome: tag, run_salt: None,
                                    },
                                ))
                                .ok()?,
                        );
                        for (job_raw, tid_raw, out_ctx) in
                            [(1, 1, seed), (2, 2, left), (3, 3, right)]
                        {
                            let job = JobId::try_new(job_raw).ok()?;
                            let tid = TransitionId::try_new(tid_raw).ok()?;
                            for cmd in [
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: tid,
                                    selected_indices: vec![0],
                                },
                                Command::SubmitJob { job, deadline_epoch_ms: None },
                                Command::MarkRunning { job },
                                Command::ReportSuccess {
                                    job,
                                    outcome: tag,
                                    output_context_id: out_ctx,
                                    proposed_expansion: None,
                                },
                            ] {
                                seq += 1;
                                drop(
                                    bogus
                                        .apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd))
                                        .ok()?,
                                );
                            }
                        }
                        seq += 1;
                        drop(
                            bogus
                                .apply(Proposal::new(
                                    EventId::try_new(1, seq).ok()?,
                                    Command::RejectCompositeEntry {
                                        parent_scope: ROOT_SCOPE_ID,
                                        transition: TransitionId::const_new::<4>(),
                                        selected_indices: vec![0, 0],
                                        reason: crate::CompositeEntryRejectionReason::ContextLimitExceeded,
                                    },
                                ))
                                .ok()?,
                        );
                        assert_eq!(
                            ExecutionState::replay_with_contexts(
                                bogus.event_log().accepted(),
                                &store
                            ),
                            Err(KernelError::CompositeEntryStillAdmissible {
                                scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<4>(),
                            })
                        );
                        Some(())
                    },
                );
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_tampered_non_monotonic_job_succeeded_fact() {
                let tag = GuardTag::const_new::<1>();
                let job = JobId::const_new::<1>();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let mut store = ContextStore::<u32>::new();
                let seed = Context::try_new(vec![10, 20]).ok().and_then(|c| store.intern(c).ok());
                let forged = Context::try_new(vec![99]).ok().and_then(|c| store.intern(c).ok());
                let checked = wf.zip(seed.zip(forged)).and_then(|(wf, (seed, forged))| {
                    let mut state = ExecutionState::new();
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: seed,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ),
                        (3, Command::SubmitJob { job, deadline_epoch_ms: None }),
                        (4, Command::MarkRunning { job }),
                        (
                            5,
                            Command::ReportSuccess {
                                job,
                                outcome: tag,
                                output_context_id: forged,
                                proposed_expansion: None,
                            },
                        ),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert_eq!(
                        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store),
                        Err(KernelError::JobOutputNotMonotonic { job, output_context_id: forged })
                    );
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }

            fn build_single_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            fn copy_to_raw_log(
                state: &ExecutionState,
            ) -> Option<symbiote_event_log::EventLog<crate::Fact>> {
                let mut raw_log = symbiote_event_log::EventLog::new();
                for ev in state.event_log().accepted() {
                    drop(raw_log.restore_accepted(ev.id(), ev.payload().clone()).ok()?);
                }
                Some(raw_log)
            }

            #[test]
            fn replays_historical_post_cancel_retry_evidence_while_rejecting_live_and_retried() {
                use crate::{
                    Fact, JobPhase, RetryEvidenceCount, RetrySafetyEvidence, RetryWitnessId,
                };

                let checked = (|| -> Option<()> {
                    let wf = build_single_atomic_wf()?;
                    let mut store = ContextStore::<u32>::new();
                    let ctx = store.intern(Context::empty()).ok()?;
                    let job = JobId::const_new::<1>();
                    let mut state = ExecutionState::new();
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ),
                        (3, Command::SubmitJob { job, deadline_epoch_ms: None }),
                        (4, Command::RequestCancel { job }),
                        (5, Command::MarkInDoubt { job }),
                    ] {
                        let ev = EventId::try_new(1, seq).ok()?;
                        drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                    }
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                    let e6 = EventId::try_new(1, 6).ok()?;
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(e6, Command::RecordRetryEvidence { job, evidence }),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(job)))
                    );

                    let mut raw_log = copy_to_raw_log(&state)?;
                    let in_doubt_id = EventId::try_new(1, 5).ok()?;
                    let hist_ev =
                        Fact::RetryEvidenceRecorded { job, evidence, causes: vec![in_doubt_id] };
                    drop(raw_log.admit(Proposal::new(e6, hist_ev), |_, _| Ok::<(), ()>(())).ok()?);

                    let mut replayed = ExecutionState::replay(raw_log.accepted()).ok()?;
                    let replayed_ctx =
                        ExecutionState::replay_with_contexts(raw_log.accepted(), &store).ok()?;
                    assert_eq!(replayed.view().job(job).map(|r| r.phase), Some(JobPhase::InDoubt));
                    assert_eq!(replayed.view().job(job).map(|r| r.cancel_requested), Some(true));
                    assert_eq!(
                        replayed.view().retry_evidence_count(job),
                        Some(RetryEvidenceCount::const_new::<1>())
                    );
                    assert_eq!(
                        replayed_ctx.view().retry_evidence_count(job),
                        Some(RetryEvidenceCount::const_new::<1>())
                    );

                    let e7 = EventId::try_new(1, 7).ok()?;
                    let retry_cmd = Command::RetryJob {
                        superseded: job,
                        replacement: JobId::const_new::<2>(),
                        evidence_event: e6,
                    };
                    assert_eq!(
                        replayed.apply(Proposal::new(e7, retry_cmd)),
                        Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(job)))
                    );
                    let forged_retry = Fact::JobRetried {
                        superseded: job,
                        replacement: JobId::const_new::<2>(),
                        evidence_event: e6,
                        causes: vec![e6, in_doubt_id],
                    };
                    drop(
                        raw_log
                            .admit(Proposal::new(e7, forged_retry), |_, _| Ok::<(), ()>(()))
                            .ok()?,
                    );
                    assert_eq!(
                        ExecutionState::replay(raw_log.accepted()),
                        Err(KernelError::CancelRequestedForbidsRetry(job))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn replays_historical_retry_evidence_above_per_job_cap_while_blocking_live() {
                use crate::{
                    Fact, MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount, RetrySafetyEvidence,
                    RetryWitnessId,
                };

                let checked = (|| -> Option<()> {
                    let wf = build_single_atomic_wf()?;
                    let mut store = ContextStore::<u32>::new();
                    let ctx = store.intern(Context::empty()).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let mut state = ExecutionState::new();
                    let mut seq = 1u64;
                    for cmd in [
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob { job: j1, deadline_epoch_ms: None },
                        Command::MarkInDoubt { job: j1 },
                    ] {
                        let ev = EventId::try_new(1, seq).ok()?;
                        drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                        seq += 1;
                    }
                    let in_doubt_ev = EventId::try_new(1, 4).ok()?;
                    for idx in 1u64..=16 {
                        let evidence = RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::try_new(idx).ok()?,
                        );
                        let ev = EventId::try_new(1, seq).ok()?;
                        let cmd = Command::RecordRetryEvidence { job: j1, evidence };
                        drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                        seq += 1;
                    }
                    let mut raw_log = copy_to_raw_log(&state)?;
                    let ev17 =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<17>());
                    let fact17 = Fact::RetryEvidenceRecorded {
                        job: j1,
                        evidence: ev17,
                        causes: vec![in_doubt_ev, EventId::try_new(1, seq - 1).ok()?],
                    };
                    drop(
                        raw_log
                            .admit(Proposal::new(EventId::try_new(1, seq).ok()?, fact17), |_, _| {
                                Ok::<(), ()>(())
                            })
                            .ok()?,
                    );
                    let mut replayed =
                        ExecutionState::replay_with_contexts(raw_log.accepted(), &store).ok()?;
                    assert_eq!(
                        replayed.view().retry_evidence_count(j1),
                        Some(RetryEvidenceCount::MAX)
                    );
                    let ev18 =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<18>());
                    assert_eq!(
                        replayed.apply(Proposal::new(
                            EventId::try_new(1, seq + 1).ok()?,
                            Command::RecordRetryEvidence { job: j1, evidence: ev18 },
                        )),
                        Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
                            job: j1,
                            max: MAX_RETRY_EVIDENCE_PER_JOB,
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn replays_historical_late_notifications_above_session_cap_while_blocking_live() {
                use crate::{
                    Fact, LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB,
                    MAX_LATE_NOTIFICATIONS_PER_SESSION, RetrySafetyEvidence, RetryWitnessId,
                    SessionLateNotificationCount,
                };

                let checked = (|| -> Option<()> {
                    let wf = build_single_atomic_wf()?;
                    let mut store = ContextStore::<u32>::new();
                    let ctx = store.intern(Context::empty()).ok()?;
                    let mut state = ExecutionState::new();
                    let mut seq = 1u64;
                    let mut push = |cmd: Command| -> Option<EventId> {
                        let ev = EventId::try_new(1, seq).ok()?;
                        seq += 1;
                        drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                        Some(ev)
                    };
                    push(Command::StartSession {
                        session: SessionId::const_new::<2>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    })?;
                    push(Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    })?;
                    let mut retired = Vec::new();
                    let mut retired_latest = Vec::new();
                    for step in 1u64..=9 {
                        let cur = JobId::try_new(step).ok()?;
                        let next = JobId::try_new(step + 1).ok()?;
                        push(Command::SubmitJob { job: cur, deadline_epoch_ms: None })?;
                        push(Command::MarkInDoubt { job: cur })?;
                        let evidence = RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::try_new(step).ok()?,
                        );
                        let ev_id = push(Command::RecordRetryEvidence { job: cur, evidence })?;
                        let retry_ev_id = push(Command::RetryJob {
                            superseded: cur,
                            replacement: next,
                            evidence_event: ev_id,
                        })?;
                        retired.push(cur);
                        retired_latest.push(retry_ev_id);
                    }
                    for &job in &retired[..8] {
                        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                            push(Command::RecordLateNotification {
                                job,
                                detail: format!("h-{idx}"),
                            })?;
                        }
                    }
                    let mut raw_log = copy_to_raw_log(&state)?;
                    let fact513 = Fact::LateNotificationRecorded {
                        job: retired[8],
                        detail: "hist-513".to_owned(),
                        causes: vec![retired_latest[8]],
                    };
                    let ev513 = EventId::try_new(1, seq).ok()?;
                    drop(
                        raw_log
                            .admit(Proposal::new(ev513, fact513), |_, _| Ok::<(), ()>(()))
                            .ok()?,
                    );
                    let mut replayed =
                        ExecutionState::replay_with_contexts(raw_log.accepted(), &store).ok()?;
                    assert_eq!(
                        replayed.view().session_late_notification_count(),
                        SessionLateNotificationCount::MAX
                    );
                    assert_eq!(
                        replayed.view().late_notification_count(retired[8]),
                        Some(LateNotificationCount::const_new::<1>())
                    );
                    assert_eq!(
                        replayed.apply(Proposal::new(
                            EventId::try_new(1, seq + 1).ok()?,
                            Command::RecordLateNotification {
                                job: retired[8],
                                detail: "live-514".to_owned(),
                            },
                        )),
                        Err(Refusal::DomainRejected(
                            KernelError::SessionLateNotificationLimitExceeded {
                                max: MAX_LATE_NOTIFICATIONS_PER_SESSION,
                            }
                        ))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod replay_with_contexts_and_max_events {
            use symbiote_context::{Context, ContextStore};

            use super::*;

            #[test]
            fn enforces_max_events_and_verifies_contexts() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let mut store = ContextStore::<u32>::new();
                let ctx = store.intern(Context::empty()).ok();
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked = wf.zip(ctx).zip(events).map(|((wf, ctx), (e1, e2))| {
                    let mut state = ExecutionState::with_max_events(2);
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: ctx,
                                        entry_outcome: GuardTag::const_new::<1>(),
                                        run_salt: None,
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    e2,
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job: JobId::const_new::<1>(),
                                        transition: t1,
                                        selected_indices: vec![0],
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                    assert_eq!(
                        ExecutionState::replay_with_contexts_and_max_events(
                            state.event_log().accepted(),
                            &store,
                            1,
                        ),
                        Err(KernelError::ReplayLogMismatch(e2))
                    );
                    assert_eq!(
                        ExecutionState::replay_with_contexts_and_max_events(
                            state.event_log().accepted(),
                            &ContextStore::<u32>::new(),
                            2,
                        ),
                        Err(KernelError::MissingContext(ctx))
                    );
                    assert_eq!(
                        ExecutionState::replay_with_contexts_and_max_events(
                            state.event_log().accepted(),
                            &store,
                            2,
                        ),
                        Ok(state)
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod restore_rejected {
            use super::*;

            #[test]
            fn records_fresh_idempotently_and_rejects_accepted_conflict() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let cap = CapabilityId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    cap,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked = wf.zip(events).map(|(wf, (accepted_id, rejected_id))| {
                    let mut state = ExecutionState::new();
                    assert!(
                        state
                            .apply(Proposal::new(
                                accepted_id,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );

                    assert_eq!(state.restore_rejected(rejected_id), Ok(()));
                    assert_eq!(state.restore_rejected(rejected_id), Ok(()));
                    assert!(state.event_log().contains_rejected(rejected_id));
                    assert_eq!(
                        state.apply(Proposal::new(
                            rejected_id,
                            Command::SubmitJob {
                                job: JobId::const_new::<1>(),
                                deadline_epoch_ms: None
                            },
                        )),
                        Err(Refusal::RepeatedRejectedId(rejected_id))
                    );

                    assert_eq!(
                        state.restore_rejected(accepted_id),
                        Err(KernelError::EventIdConflict(accepted_id))
                    );
                    assert!(!state.event_log().contains_rejected(accepted_id));

                    let mut capped = ExecutionState::with_max_events(1);
                    assert_eq!(capped.restore_rejected(rejected_id), Ok(()));
                    assert_eq!(capped.restore_rejected(rejected_id), Ok(()));
                    if let Ok(extra_id) = EventId::try_new(1, 3) {
                        assert_eq!(
                            capped.restore_rejected(extra_id),
                            Err(KernelError::EventLogCapacityExceeded)
                        );
                        assert!(!capped.event_log().contains_rejected(extra_id));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    pub(super) mod execution_view {
        use super::*;
        use crate::domain::{RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId};

        mod derive_composite_entry_input {
            use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
            use symbiote_petri::{FireError, PortKind};

            use super::*;
            use crate::protocol::{CompositeEntryInput, KernelError, ReadyTransition};

            fn composite_join_workflow(
                control_only: bool,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let child = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<9>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let comp_inputs = if control_only {
                    vec![InputPort::control(p2, None), InputPort::control(p3, None)]
                } else {
                    vec![InputPort::dependency(p2, None), InputPort::control(p3, None)]
                };
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_composite(
                    TransitionId::const_new::<2>(),
                    comp_inputs,
                    vec![p4],
                    child,
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2]).ok()?;
                WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()
            }

            fn advance_to_ready_composite(
                wf: WorkflowNet<CapabilityId, GuardTag>,
                ctx: ContextId,
                entry_outcome: GuardTag,
                job_outcome: GuardTag,
            ) -> Option<ExecutionState> {
                let mut state = ExecutionState::new();
                let job = JobId::const_new::<1>();
                let cmds = [
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome,
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job, deadline_epoch_ms: None },
                    Command::MarkRunning { job },
                    Command::ReportSuccess {
                        job,
                        outcome: job_outcome,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    },
                ];
                for (idx, cmd) in cmds.into_iter().enumerate() {
                    let eid = EventId::try_new(1, (idx as u64) + 1).ok()?;
                    drop(state.apply(Proposal::new(eid, cmd)).ok()?);
                }
                Some(state)
            }

            #[test]
            fn joins_dependency_ports_and_returns_typed_errors_for_invalid_inputs() {
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let mut store = ContextStore::<u32>::new();
                let ctx1 = Context::try_new(vec![10, 20])
                    .ok()
                    .and_then(|c| store.intern(c).ok())
                    .unwrap_or(ContextId::const_new::<1>());
                let checked = composite_join_workflow(false)
                    .and_then(|wf| {
                        let mut unadvanced = ExecutionState::new();
                        let e1 = EventId::try_new(1, 1).ok()?;
                        drop(
                            unadvanced
                                .apply(Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf.clone(),
                                        initial_context_id: ctx1,
                                        entry_outcome: g1,
                                        run_salt: None,
                                    },
                                ))
                                .ok()?,
                        );
                        let advanced = advance_to_ready_composite(wf, ctx1, g1, g2)?;
                        Some((unadvanced, advanced))
                    })
                    .map(|(unadvanced, state)| {
                        let atomic_ready = unadvanced.view().ready_atomic_transitions()[0].clone();
                        assert_eq!(
                            unadvanced.view().derive_composite_entry_input(&atomic_ready, &store),
                            Err(KernelError::ExpectedCompositeTransition(
                                TransitionId::const_new::<1>()
                            ))
                        );

                        let ready = state.view().ready_composite_entries()[0].clone();
                        assert_eq!(
                            state.view().derive_composite_entry_input(&ready, &store),
                            Context::try_new(vec![10, 20])
                                .map(|context| CompositeEntryInput { context, outcome: g2 })
                                .map_err(KernelError::Context)
                        );
                        let bad_index =
                            ReadyTransition { selected_indices: vec![9, 0], ..ready.clone() };
                        assert_eq!(
                            state.view().derive_composite_entry_input(&bad_index, &store),
                            Err(KernelError::Petri(FireError::TokenIndexOutOfBounds {
                                place: PlaceId::const_new::<2>(),
                                index: 9,
                                available: 1,
                            }))
                        );
                        let bad_scope = ReadyTransition {
                            scope: ScopeInstanceId::const_new::<99>(),
                            ..ready.clone()
                        };
                        assert_eq!(
                            state.view().derive_composite_entry_input(&bad_scope, &store),
                            Err(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
                        );
                        assert_eq!(
                            state
                                .view()
                                .derive_composite_entry_input(&ready, &ContextStore::<u32>::new()),
                            Err(KernelError::MissingContext(ctx1))
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn handles_control_only_composite_and_context_join_overflow() {
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let ctx1 = ContextId::const_new::<1>();
                let checked = composite_join_workflow(true)
                    .and_then(|wf| advance_to_ready_composite(wf, ctx1, g1, g2))
                    .map(|ctrl_state| {
                        let ctrl_ready = ctrl_state.view().ready_composite_entries()[0].clone();
                        assert_eq!(
                            ctrl_state.view().derive_composite_entry_input(
                                &ctrl_ready,
                                &ContextStore::<u32>::new()
                            ),
                            Ok(CompositeEntryInput { context: Context::empty(), outcome: g2 })
                        );
                    });
                assert_eq!(checked, Some(()));

                let mut store = ContextStore::<usize>::new();
                let left =
                    Context::try_new((0..200).collect()).ok().and_then(|c| store.intern(c).ok());
                let right = Context::try_new((200..(200 + MAX_CONTEXT_ITEMS - 100)).collect())
                    .ok()
                    .and_then(|c| store.intern(c).ok());
                assert_eq!(
                    left.zip(right).and_then(|(l, r)| {
                        EventId::try_new(1, 1).ok().map(|e1| {
                            let tokens = vec![
                                (PortKind::Dependency, KernelToken::new(e1, l, g1)),
                                (PortKind::Dependency, KernelToken::new(e1, r, g1)),
                            ];
                            ExecutionState::new().join_dependency_contexts(&tokens, &store)
                        })
                    }),
                    Some(Err(KernelError::Context(ContextError::LimitExceeded)))
                );
            }

            fn flatten_slice_join(
                res: Result<Option<crate::state::BorrowedSliceJoin<'_, u8>>, KernelError>,
            ) -> Result<Option<Vec<u8>>, KernelError> {
                res.map(|opt| {
                    opt.map(|(slices, _)| slices.into_iter().flatten().copied().collect())
                })
            }

            #[test]
            fn provenance_join_handles_duplicate_roots_and_falls_back_on_inconsistent_lineage() {
                use std::collections::BTreeMap;

                use crate::state::{TokenLineage, try_provenance_join_slices};

                let checked = (|| -> Option<()> {
                    let e1 = EventId::try_new(1, 1).ok()?;
                    let e2 = EventId::try_new(1, 2).ok()?;
                    let e3 = EventId::try_new(1, 3).ok()?;
                    let e4 = EventId::try_new(1, 4).ok()?;
                    let mut store = ContextStore::<u8>::new();
                    let c_root = store.intern(Context::try_new(vec![1, 2]).ok()?).ok()?;
                    let c_short = store.intern(Context::try_new(vec![1]).ok()?).ok()?;
                    let c_diff = store.intern(Context::try_new(vec![9, 9]).ok()?).ok()?;
                    let c_ext = store.intern(Context::try_new(vec![1, 2, 3]).ok()?).ok()?;

                    // Duplicate roots [e1, e1] emit e1 once.
                    let mut lin = BTreeMap::new();
                    drop(lin.insert(
                        e1,
                        TokenLineage {
                            context_id: c_root,
                            dep_origins: Vec::new(),
                            is_passthrough: false,
                            verified_contributions: None,
                        },
                    ));
                    assert_eq!(
                        flatten_slice_join(try_provenance_join_slices(&[e1, e1], &lin, &store)),
                        Ok(Some(vec![1, 2]))
                    );

                    // Shared ancestor diamond with repeated parent references in sub_order.
                    drop(lin.insert(
                        e2,
                        TokenLineage {
                            context_id: c_ext,
                            dep_origins: vec![e1, e1],
                            is_passthrough: false,
                            verified_contributions: None,
                        },
                    ));
                    drop(lin.insert(
                        e3,
                        TokenLineage {
                            context_id: c_ext,
                            dep_origins: vec![e2, e1],
                            is_passthrough: true,
                            verified_contributions: None,
                        },
                    ));
                    assert_eq!(
                        flatten_slice_join(try_provenance_join_slices(&[e3], &lin, &store)),
                        Ok(Some(vec![1, 2, 3]))
                    );

                    // Non-empty passthrough returns Ok(None) (falls back to Context::join).
                    let mut bad_pass = lin.clone();
                    drop(bad_pass.insert(
                        e4,
                        TokenLineage {
                            context_id: c_ext,
                            dep_origins: vec![e1],
                            is_passthrough: true,
                            verified_contributions: None,
                        },
                    ));
                    assert_eq!(try_provenance_join_slices(&[e4], &bad_pass, &store), Ok(None));

                    // Shorter-than-prefix child and mismatched-prefix child return Ok(None).
                    let mut short_lin = lin.clone();
                    drop(short_lin.insert(
                        e4,
                        TokenLineage {
                            context_id: c_short,
                            dep_origins: vec![e2],
                            is_passthrough: false,
                            verified_contributions: None,
                        },
                    ));
                    assert_eq!(try_provenance_join_slices(&[e4], &short_lin, &store), Ok(None));

                    let mut diff_lin = lin.clone();
                    drop(diff_lin.insert(
                        e4,
                        TokenLineage {
                            context_id: c_diff,
                            dep_origins: vec![e1],
                            is_passthrough: false,
                            verified_contributions: None,
                        },
                    ));
                    assert_eq!(try_provenance_join_slices(&[e4], &diff_lin, &store), Ok(None));

                    // Missing ancestor ContextId in store fails closed with MissingContext.
                    let missing_id = ContextId::const_new::<999>();
                    let mut missing_lin = lin;
                    drop(missing_lin.insert(
                        e4,
                        TokenLineage {
                            context_id: missing_id,
                            dep_origins: vec![e1],
                            is_passthrough: false,
                            verified_contributions: None,
                        },
                    ));
                    assert_eq!(
                        try_provenance_join_slices(&[e4], &missing_lin, &store),
                        Err(KernelError::MissingContext(missing_id))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            fn build_n_branch_composite_fan_in_workflow(
                branches: usize,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p_entry = PlaceId::const_new::<1>();
                let p_exit = PlaceId::const_new::<200>();
                let mut places = vec![p_entry, p_exit];
                let mut fork_outs = Vec::with_capacity(branches);
                let mut join_ins = Vec::with_capacity(branches);
                let mut transitions = Vec::new();
                for i in 0..branches {
                    let p_in = PlaceId::try_new(u16::try_from(10 + i).ok()?).ok()?;
                    let p_out = PlaceId::try_new(u16::try_from(100 + i).ok()?).ok()?;
                    places.push(p_in);
                    places.push(p_out);
                    fork_outs.push(p_in);
                    join_ins.push(InputPort::dependency(p_out, None));
                    transitions.push(
                        Transition::try_atomic(
                            TransitionId::try_new(u16::try_from(10 + i).ok()?).ok()?,
                            vec![InputPort::dependency(p_in, None)],
                            vec![p_out],
                            CapabilityId::try_new(u16::try_from(10 + i).ok()?).ok()?,
                        )
                        .ok()?,
                    );
                }
                transitions.push(
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p_entry, None)],
                        fork_outs,
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?,
                );
                let child_p1 = PlaceId::const_new::<1>();
                let child_p2 = PlaceId::const_new::<2>();
                let child_wf = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![child_p1, child_p2],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(child_p1, None)],
                                vec![child_p2],
                                CapabilityId::const_new::<200>(),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    child_p1,
                    child_p2,
                    Vec::new(),
                )
                .ok()?;
                transitions.push(
                    Transition::try_composite(
                        TransitionId::const_new::<200>(),
                        join_ins,
                        vec![p_exit],
                        child_wf,
                    )
                    .ok()?,
                );
                WorkflowNet::try_new(
                    PetriNet::try_new(places, transitions).ok()?,
                    p_entry,
                    p_exit,
                    Vec::new(),
                )
                .ok()
            }

            #[derive(Debug)]
            struct CloneCountedPayload {
                bytes: usize,
                clones: std::sync::Arc<core::sync::atomic::AtomicUsize>,
            }

            impl Clone for CloneCountedPayload {
                fn clone(&self) -> Self {
                    let _ = self.clones.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    Self { bytes: self.bytes, clones: std::sync::Arc::clone(&self.clones) }
                }
            }

            impl PartialEq for CloneCountedPayload {
                fn eq(&self, other: &Self) -> bool {
                    self.bytes == other.bytes
                }
            }

            impl Eq for CloneCountedPayload {}

            impl core::hash::Hash for CloneCountedPayload {
                fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                    self.bytes.hash(state);
                }
            }

            impl symbiote_context::ContextItemBytes for CloneCountedPayload {
                fn context_item_bytes(&self) -> usize {
                    self.bytes
                }
            }

            fn complete_n_branch_composite_fan_in_jobs(
                branches: usize,
                seed_id: ContextId,
                branch_output_id: ContextId,
                store: &ContextStore<CloneCountedPayload>,
            ) -> Option<(ExecutionState, u64)> {
                let tag = GuardTag::const_new::<1>();
                let wf = build_n_branch_composite_fan_in_workflow(branches)?;
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                let mut apply = |st: &mut ExecutionState, cmd: Command| -> Option<()> {
                    let eid = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    drop(st.apply_with_contexts(Proposal::new(eid, cmd), store).ok()?);
                    Some(())
                };
                for cmd in [
                    Command::StartSession {
                        session: SessionId::const_new::<64>(),
                        workflow: wf,
                        initial_context_id: seed_id,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob { job: JobId::const_new::<1>(), deadline_epoch_ms: None },
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: seed_id,
                        proposed_expansion: None,
                    },
                ] {
                    apply(&mut state, cmd)?;
                }
                for i in 0..branches {
                    let job = JobId::try_new(u64::try_from(10 + i).ok()?).ok()?;
                    let tr = TransitionId::try_new(u16::try_from(10 + i).ok()?).ok()?;
                    for cmd in [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob { job, deadline_epoch_ms: None },
                        Command::MarkRunning { job },
                        Command::ReportSuccess {
                            job,
                            outcome: tag,
                            output_context_id: branch_output_id,
                            proposed_expansion: None,
                        },
                    ] {
                        apply(&mut state, cmd)?;
                    }
                }
                Some((state, seq))
            }

            #[test]
            fn oversized_sixty_four_branch_fan_in_fails_byte_cap_with_zero_item_clones() {
                use core::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::Arc;

                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                let checked = (|| -> Option<()> {
                    const BRANCHES: usize = 64;
                    let clones = Arc::new(AtomicUsize::new(0));
                    let mut store = ContextStore::<CloneCountedPayload>::new();
                    let seed_id = store.intern(Context::empty()).ok()?;
                    let big_id = store
                        .intern(
                            Context::try_new(vec![CloneCountedPayload {
                                bytes: MAX_CONTEXT_TOTAL_BYTES,
                                clones: Arc::clone(&clones),
                            }])
                            .ok()?,
                        )
                        .ok()?;
                    let (mut state, seq) =
                        complete_n_branch_composite_fan_in_jobs(BRANCHES, seed_id, big_id, &store)?;

                    // Reset clone counter before 64-branch x 2 MiB = 128 MiB fan-in derivation & rejection.
                    clones.store(0, Ordering::Relaxed);
                    let ready = state.view().ready_composite_entries().into_iter().next()?;
                    assert_eq!(
                        state.view().derive_composite_entry_input(&ready, &store),
                        Err(KernelError::Context(ContextError::ByteLimitExceeded))
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);

                    // Unchecked replayed state also enforces borrowed byte cap with 0 clones.
                    let unchecked = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    assert_eq!(
                        unchecked.view().derive_composite_entry_input(&ready, &store),
                        Err(KernelError::Context(ContextError::ByteLimitExceeded))
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);

                    // RejectCompositeEntry { RecordTooLarge } validates & replays with 0 clones!
                    let reject_eid = EventId::try_new(1, seq).ok()?;
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    reject_eid,
                                    Command::RejectCompositeEntry {
                                        parent_scope: ready.scope,
                                        transition: ready.transition,
                                        selected_indices: ready.selected_indices,
                                        reason:
                                            crate::CompositeEntryRejectionReason::RecordTooLarge,
                                    },
                                ),
                                &store,
                            )
                            .ok()?,
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);
                    drop(
                        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)
                            .ok()?,
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod is_all_scopes_drained {
            use super::*;

            #[test]
            fn returns_false_while_any_scope_has_work_and_true_once_drained() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let events = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok())
                    .zip(EventId::try_new(1, 4).ok())
                    .zip(EventId::try_new(1, 5).ok());
                let checked = wf.zip(events).map(|(wf, ((((e1, e2), e3), e4), e5))| {
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    assert!(state.view().is_all_scopes_drained());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(!state.view().is_all_scopes_drained());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok()
                    );
                    assert!(!state.view().is_all_scopes_drained());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e3,
                                Command::SubmitJob { job, deadline_epoch_ms: None }
                            ))
                            .is_ok()
                    );
                    assert!(state.apply(Proposal::new(e4, Command::MarkRunning { job })).is_ok());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e5,
                                Command::ReportSuccess {
                                    job,
                                    outcome: GuardTag::const_new::<1>(),
                                    output_context_id: ContextId::const_new::<1>(),
                                    proposed_expansion: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(state.view().is_root_exited());
                    assert!(state.view().is_all_scopes_drained());
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod retry_evidence {
            use super::*;

            #[test]
            fn returns_recorded_attestation_and_none_for_unknown_job_or_event() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let events = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok())
                    .zip(EventId::try_new(1, 4).ok())
                    .zip(EventId::try_new(1, 5).ok());
                let checked = wf.zip(events).map(|(wf, ((((e1, e2), e3), e4), e5))| {
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply(Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply(Proposal::new(
                                e3,
                                Command::SubmitJob { job, deadline_epoch_ms: None }
                            ))
                            .is_ok()
                    );
                    assert!(state.apply(Proposal::new(e4, Command::MarkInDoubt { job })).is_ok());
                    assert_eq!(state.view().retry_evidence(job, e5), None);
                    assert!(
                        state
                            .apply(Proposal::new(
                                e5,
                                Command::RecordRetryEvidence { job, evidence },
                            ))
                            .is_ok()
                    );
                    assert_eq!(state.view().retry_evidence(job, e5), Some(&evidence));
                    assert_eq!(state.view().retry_evidence(job, e4), None);
                    assert_eq!(state.view().retry_evidence(JobId::const_new::<9>(), e5), None);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod retry_evidence_count {
            use super::*;
            use crate::{KernelError, MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

            #[test]
            fn tracks_bounded_per_job_retry_evidence_and_rejects_excess() {
                let checked = (|| -> Option<()> {
                    let (p1, p2, t1) = (
                        PlaceId::const_new::<1>(),
                        PlaceId::const_new::<2>(),
                        TransitionId::const_new::<1>(),
                    );
                    let tr = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    assert_eq!(state.view().retry_evidence_count(job), None);
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ),
                        (3, Command::SubmitJob { job, deadline_epoch_ms: None }),
                        (4, Command::MarkInDoubt { job }),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert_eq!(
                        state.view().retry_evidence_count(job),
                        Some(RetryEvidenceCount::ZERO)
                    );
                    for i in 1..=u64::try_from(MAX_RETRY_EVIDENCE_PER_JOB).ok()? {
                        let ev =
                            RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_new(i).ok()?);
                        drop(
                            state
                                .apply(Proposal::new(
                                    EventId::try_new(1, 4 + i).ok()?,
                                    Command::RecordRetryEvidence { job, evidence: ev },
                                ))
                                .ok()?,
                        );
                        assert_eq!(
                            state
                                .view()
                                .retry_evidence_count(job)
                                .map(RetryEvidenceCount::as_usize),
                            Some(usize::try_from(i).ok()?)
                        );
                    }
                    assert_eq!(
                        state.view().retry_evidence_count(job),
                        Some(RetryEvidenceCount::MAX)
                    );
                    let overflow_ev =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<999>());
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 100).ok()?,
                            Command::RecordRetryEvidence { job, evidence: overflow_ev },
                        )),
                        Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
                            job,
                            max: MAX_RETRY_EVIDENCE_PER_JOB,
                        }))
                    );
                    let mut replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    replayed.restore_rejected(EventId::try_new(1, 100).ok()?).ok()?;
                    assert_eq!(replayed, state);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod session_late_notification_count {
            use super::*;
            use crate::{
                KernelError, MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_LATE_NOTIFICATIONS_PER_SESSION,
                SessionLateNotificationCount,
            };

            fn setup_nine_retired_jobs() -> Option<(ExecutionState, Vec<JobId>, u64)> {
                let (p1, p2, t1) = (
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    TransitionId::const_new::<1>(),
                );
                let tr = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                let mut apply_next = |st: &mut ExecutionState, cmd: Command| -> Option<EventId> {
                    let id = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    Some(st.apply(Proposal::new(id, cmd)).ok()?.id())
                };
                assert_eq!(
                    state.view().session_late_notification_count(),
                    SessionLateNotificationCount::ZERO
                );
                let _ = apply_next(
                    &mut state,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                )?;
                let mut current = JobId::const_new::<1>();
                let _ = apply_next(
                    &mut state,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: current,
                        transition: t1,
                        selected_indices: vec![0],
                    },
                )?;
                let mut retired = Vec::new();
                for step in 1u64..=9 {
                    let _ = apply_next(
                        &mut state,
                        Command::SubmitJob { job: current, deadline_epoch_ms: None },
                    )?;
                    let _ = apply_next(&mut state, Command::MarkInDoubt { job: current })?;
                    let ev =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_new(step).ok()?);
                    let ev_id = apply_next(
                        &mut state,
                        Command::RecordRetryEvidence { job: current, evidence: ev },
                    )?;
                    let replacement = JobId::try_new(step + 1).ok()?;
                    let _ = apply_next(
                        &mut state,
                        Command::RetryJob {
                            superseded: current,
                            replacement,
                            evidence_event: ev_id,
                        },
                    )?;
                    retired.push(current);
                    current = replacement;
                }
                Some((state, retired, seq))
            }

            #[test]
            fn bounds_total_late_notifications_across_multiple_retried_jobs() {
                let checked = (|| -> Option<()> {
                    let (mut state, retired, mut seq) = setup_nine_retired_jobs()?;
                    for &job in &retired[..8] {
                        for n in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                            let id = EventId::try_new(1, seq).ok()?;
                            seq += 1;
                            drop(
                                state
                                    .apply(Proposal::new(
                                        id,
                                        Command::RecordLateNotification {
                                            job,
                                            detail: format!("late-{n}"),
                                        },
                                    ))
                                    .ok()?,
                            );
                        }
                    }
                    assert_eq!(
                        state.view().session_late_notification_count(),
                        SessionLateNotificationCount::MAX
                    );
                    let overflow_id = EventId::try_new(1, seq).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            overflow_id,
                            Command::RecordLateNotification {
                                job: retired[8],
                                detail: "session-overflow".to_owned(),
                            },
                        )),
                        Err(Refusal::DomainRejected(
                            KernelError::SessionLateNotificationLimitExceeded {
                                max: MAX_LATE_NOTIFICATIONS_PER_SESSION,
                            }
                        ))
                    );
                    let mut replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    replayed.restore_rejected(overflow_id).ok()?;
                    assert_eq!(replayed, state);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod cancel_requested_event {
            use super::*;
            use crate::{JobPhase, KernelError};

            #[test]
            fn exposes_cancel_event_and_rejects_mismatched_cancel_token() {
                let checked = (|| -> Option<()> {
                    let (p1, p2, t1) = (
                        PlaceId::const_new::<1>(),
                        PlaceId::const_new::<2>(),
                        TransitionId::const_new::<1>(),
                    );
                    let tr = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    assert_eq!(state.view().cancel_requested_event(job), None);
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ),
                        (3, Command::SubmitJob { job, deadline_epoch_ms: None }),
                        (4, Command::MarkRunning { job }),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert_eq!(state.view().cancel_requested_event(job), None);
                    let cancel_ev = EventId::try_new(1, 5).ok()?;
                    drop(
                        state
                            .apply(Proposal::new(cancel_ev, Command::RequestCancel { job }))
                            .ok()?,
                    );
                    assert_eq!(state.view().cancel_requested_event(job), Some(cancel_ev));

                    // Wrong token is refused with CancelRequestMismatch without transitioning phase.
                    let wrong_ev = EventId::try_new(1, 1).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 6).ok()?,
                            Command::AcknowledgeCancel { job, cancel_event: Some(wrong_ev) },
                        )),
                        Err(Refusal::DomainRejected(KernelError::CancelRequestMismatch {
                            job,
                            expected: cancel_ev,
                            supplied: wrong_ev,
                        }))
                    );
                    assert_eq!(state.view().job(job).map(|r| r.phase), Some(JobPhase::Running));

                    // Matching token transitions Running -> CancelObserved cleanly.
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 7).ok()?,
                                Command::AcknowledgeCancel { job, cancel_event: Some(cancel_ev) },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        state.view().job(job).map(|r| r.phase),
                        Some(JobPhase::CancelObserved)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod scope_workflow {
            use super::*;

            #[test]
            fn returns_active_workflow_for_known_scopes_and_none_for_unknown() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let child_wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<2>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let parent_wf = child_wf
                    .as_ref()
                    .and_then(|c| {
                        Transition::try_composite(
                            t1,
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            c.clone(),
                        )
                        .ok()
                    })
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked =
                    child_wf.zip(parent_wf).zip(events).map(|((child_wf, parent_wf), (e1, e2))| {
                        let mut state = ExecutionState::new();
                        assert_eq!(state.view().scope_workflow(ROOT_SCOPE_ID), None);
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: parent_wf.clone(),
                                        initial_context_id: ContextId::const_new::<1>(),
                                        entry_outcome: GuardTag::const_new::<1>(),
                                        run_salt: None,
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(state.view().scope_workflow(ROOT_SCOPE_ID), Some(&parent_wf));
                        let child_scope = ScopeInstanceId::const_new::<2>();
                        assert_eq!(state.view().scope_workflow(child_scope), None);
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e2,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope,
                                        transition: t1,
                                        selected_indices: vec![0],
                                        entry_context_id: ContextId::const_new::<1>(),
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(state.view().scope_workflow(child_scope), Some(&child_wf));
                        assert_eq!(
                            state.view().scope_workflow(ScopeInstanceId::const_new::<99>()),
                            None
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }

        fn build_sibling_root_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5],
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p4],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None)],
                        vec![p5],
                        CapabilityId::const_new::<4>(),
                    )
                    .ok()?,
                ],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
        }

        fn build_single_cap_child(
            cap: CapabilityId,
        ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                cap,
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
            WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
        }

        pub(in crate::state) fn seed_sibling_continuation_state(
            first_cap: CapabilityId,
            second_cap: CapabilityId,
            ctx_b: ContextId,
            tag_b: GuardTag,
        ) -> Option<(ExecutionState, EventId)> {
            use crate::domain::RevisionId;

            let root_wf = build_sibling_root_workflow()?;
            let first_child = build_single_cap_child(first_cap)?;
            let second_child = build_single_cap_child(second_cap)?;
            let g1 = GuardTag::const_new::<1>();
            let ctx1 = ContextId::const_new::<1>();
            let mut state = ExecutionState::new();
            let mut seq = 1u64;
            let mut step = |cmd: Command| -> Option<EventId> {
                let eid = EventId::try_new(1, seq).ok()?;
                seq += 1;
                state.apply(Proposal::new(eid, cmd)).ok().map(|acc| acc.id())
            };
            let _ = step(Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: root_wf,
                initial_context_id: ctx1,
                entry_outcome: g1,
                run_salt: None,
            })?;
            for (job, tr, ctx) in [
                (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx1),
                (
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    ContextId::const_new::<2>(),
                ),
                (
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<3>(),
                    ContextId::const_new::<3>(),
                ),
            ] {
                let _ = step(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition: tr,
                    selected_indices: vec![0],
                })?;
                let _ = step(Command::SubmitJob { job, deadline_epoch_ms: None })?;
                let _ = step(Command::MarkRunning { job })?;
                let _ = step(Command::ReportSuccess {
                    job,
                    outcome: g1,
                    output_context_id: ctx,
                    proposed_expansion: None,
                })?;
            }
            let first_job = JobId::const_new::<4>();
            let second_job = JobId::const_new::<5>();
            for job in [first_job, second_job] {
                let _ = step(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0],
                })?;
                let _ = step(Command::SubmitJob { job, deadline_epoch_ms: None })?;
                let _ = step(Command::MarkRunning { job })?;
            }
            let first_res = step(Command::ReportSuccess {
                job: first_job,
                outcome: g1,
                output_context_id: ContextId::const_new::<10>(),
                proposed_expansion: Some(first_child),
            })?;
            let second_res = step(Command::ReportSuccess {
                job: second_job,
                outcome: tag_b,
                output_context_id: ctx_b,
                proposed_expansion: Some(second_child),
            })?;
            let _ = step(Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: first_res,
                new_revision: RevisionId::const_new::<2>(),
            })?;
            let _ = step(Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: second_res,
                new_revision: RevisionId::const_new::<3>(),
            })?;
            Some((state, second_res))
        }

        mod scope_continuations {
            use symbiote_petri::TransitionBody;

            use super::*;
            use crate::domain::RevisionId;

            #[test]
            fn returns_isolated_continuations_in_revision_order_and_empty_for_unknown() {
                let empty = ExecutionState::new();
                assert_eq!(empty.view().scope_continuations(ROOT_SCOPE_ID), Vec::new());

                let first_cap = CapabilityId::const_new::<101>();
                let second_cap = CapabilityId::const_new::<102>();
                let checked = seed_sibling_continuation_state(
                    first_cap,
                    second_cap,
                    ContextId::const_new::<20>(),
                    GuardTag::const_new::<1>(),
                )
                .map(|(state, _)| {
                    let view = state.view();
                    let conts = view.scope_continuations(ROOT_SCOPE_ID);
                    assert_eq!(conts.len(), 1);
                    assert_eq!(conts[0].0, RevisionId::const_new::<3>());
                    let cont_caps: Vec<CapabilityId> = conts[0]
                        .1
                        .net()
                        .transitions()
                        .iter()
                        .filter_map(|tr| match tr.body() {
                            TransitionBody::Atomic(cap) => Some(*cap),
                            TransitionBody::Composite(_) => None,
                        })
                        .collect();
                    assert_eq!(cont_caps, vec![second_cap]);
                    assert_eq!(
                        view.scope_continuations(ScopeInstanceId::const_new::<99>()),
                        Vec::new()
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod scope_continuation_marking {
            use super::*;
            use crate::domain::{KernelToken, RevisionId};

            #[test]
            fn returns_continuation_marking_for_active_revision_and_none_otherwise() {
                let empty = ExecutionState::new();
                assert_eq!(
                    empty.view().scope_continuation_marking(ROOT_SCOPE_ID, INITIAL_REVISION_ID),
                    None
                );

                let ctx_b = ContextId::const_new::<20>();
                let tag_b = GuardTag::const_new::<2>();
                let checked = seed_sibling_continuation_state(
                    CapabilityId::const_new::<101>(),
                    CapabilityId::const_new::<102>(),
                    ctx_b,
                    tag_b,
                )
                .map(|(state, second_res)| {
                    let view = state.view();
                    let cont_wf = view.scope_continuations(ROOT_SCOPE_ID)[0].1;
                    let expected_tok = KernelToken::new(second_res, ctx_b, tag_b);
                    assert_eq!(
                        view.scope_continuation_marking(ROOT_SCOPE_ID, INITIAL_REVISION_ID),
                        None
                    );
                    assert_eq!(
                        view.scope_continuation_marking(
                            ROOT_SCOPE_ID,
                            RevisionId::const_new::<2>()
                        ),
                        None
                    );
                    assert_eq!(
                        view.scope_continuation_marking(
                            ROOT_SCOPE_ID,
                            RevisionId::const_new::<3>()
                        )
                        .map(|m| m.tokens_at(cont_wf.entry())),
                        Some(&[expected_tok][..])
                    );
                    assert_eq!(
                        view.scope_continuation_marking(
                            ScopeInstanceId::const_new::<99>(),
                            RevisionId::const_new::<3>()
                        ),
                        None
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod pending_splice_admissibility {
            use super::*;
            use crate::domain::{ScopeInstanceId, SpliceAdmissibility};

            fn linear_workflow(
                steps: usize,
                cap: CapabilityId,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let mut places = Vec::with_capacity(steps + 1);
                for idx in 1..=(steps + 1) {
                    places.push(PlaceId::try_new(u16::try_from(idx).ok()?).ok()?);
                }
                let mut transitions = Vec::with_capacity(steps);
                for idx in 0..steps {
                    let tid = TransitionId::try_new(u16::try_from(idx + 1).ok()?).ok()?;
                    transitions.push(
                        Transition::try_atomic(
                            tid,
                            vec![InputPort::dependency(places[idx], None)],
                            vec![places[idx + 1]],
                            cap,
                        )
                        .ok()?,
                    );
                }
                let net = PetriNet::try_new(places.clone(), transitions).ok()?;
                WorkflowNet::try_new(net, places[0], places[steps], Vec::new()).ok()
            }

            fn state_with_running_job(
                root_wf: WorkflowNet<CapabilityId, GuardTag>,
            ) -> Option<(ExecutionState, EventId, EventId)> {
                let e1 = EventId::try_new(1, 1).ok()?;
                let e2 = EventId::try_new(1, 2).ok()?;
                let e3 = EventId::try_new(1, 3).ok()?;
                let e4 = EventId::try_new(1, 4).ok()?;
                let e5 = EventId::try_new(1, 5).ok()?;
                let j1 = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                drop(
                    state
                        .apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: root_wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            e3,
                            Command::SubmitJob { job: j1, deadline_epoch_ms: None },
                        ))
                        .ok()?,
                );
                drop(state.apply(Proposal::new(e4, Command::MarkRunning { job: j1 })).ok()?);
                Some((state, e1, e5))
            }

            #[test]
            fn classifies_admissible_inadmissible_and_missing_pending_splices() {
                let root_wf = linear_workflow(1, CapabilityId::const_new::<1>());
                let small_wf = linear_workflow(1, CapabilityId::const_new::<2>());
                let oversized_wf = linear_workflow(255, CapabilityId::const_new::<3>());
                let checked = root_wf
                    .and_then(state_with_running_job)
                    .zip(small_wf.zip(oversized_wf))
                    .map(|((mut st_ok, e1, e5), (small_wf, oversized_wf))| {
                        let ctx = ContextId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut st_bad = st_ok.clone();

                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            None
                        );
                        assert!(
                            st_ok
                                .apply(Proposal::new(
                                    e5,
                                    Command::ReportSuccess {
                                        job: j1,
                                        outcome: tag,
                                        output_context_id: ctx,
                                        proposed_expansion: Some(small_wf),
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            Some(SpliceAdmissibility::Admissible)
                        );
                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(ROOT_SCOPE_ID, e1),
                            None
                        );
                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(
                                ScopeInstanceId::const_new::<2>(),
                                e5
                            ),
                            None
                        );

                        assert!(
                            st_bad
                                .apply(Proposal::new(
                                    e5,
                                    Command::ReportSuccess {
                                        job: j1,
                                        outcome: tag,
                                        output_context_id: ctx,
                                        proposed_expansion: Some(oversized_wf),
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(
                            st_bad.view().pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            Some(SpliceAdmissibility::Inadmissible)
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod late_notifications {
            use super::*;
            use crate::domain::FailureKind;

            fn single_atomic_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            #[test]
            fn sorted_event_ids_orders_ascending_and_deduplicates_idempotently() {
                let events = EventId::try_new(3, 1)
                    .ok()
                    .zip(EventId::try_new(2, 2).ok())
                    .zip(EventId::try_new(2, 1).ok());
                let checked = events.map(|((e_hi, e_mid), e_lo)| {
                    let mut ids = crate::state::SortedEventIds::default();
                    assert_eq!(ids.as_slice(), &[]);
                    ids.insert(e_hi);
                    ids.insert(e_lo);
                    ids.insert(e_mid);
                    ids.insert(e_mid);
                    ids.insert(e_lo);
                    assert_eq!(ids.as_slice(), &[e_lo, e_mid, e_hi]);
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn converges_to_canonical_event_id_order_across_arrival_orders() {
                let ids = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok())
                    .zip(EventId::try_new(2, 1).ok());
                let late_ids = EventId::try_new(4, 1)
                    .ok()
                    .zip(EventId::try_new(3, 2).ok())
                    .zip(EventId::try_new(2, 2).ok());
                let checked = single_atomic_workflow().zip(ids).zip(late_ids).map(
                    |((wf, (((e1, e2), e3), e4)), ((l_hi, l_mid), l_lo))| {
                        let job = JobId::const_new::<1>();
                        let mut state = ExecutionState::new();
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: ContextId::const_new::<1>(),
                                        entry_outcome: GuardTag::const_new::<1>(),
                                        run_salt: None,
                                    },
                                ))
                                .is_ok()
                        );
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e2,
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job,
                                        transition: TransitionId::const_new::<1>(),
                                        selected_indices: vec![0],
                                    },
                                ))
                                .is_ok()
                        );
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e3,
                                    Command::SubmitJob { job, deadline_epoch_ms: None }
                                ))
                                .is_ok()
                        );
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e4,
                                    Command::ReportFailure { job, reason: FailureKind::TimedOut },
                                ))
                                .is_ok()
                        );
                        // Apply concurrent late notifications in descending EventId order.
                        for (id, detail) in
                            [(l_hi, "late-hi"), (l_mid, "late-mid"), (l_lo, "late-lo")]
                        {
                            assert!(
                                state
                                    .apply(Proposal::new(
                                        id,
                                        Command::RecordLateNotification {
                                            job,
                                            detail: detail.to_owned(),
                                        },
                                    ))
                                    .is_ok()
                            );
                        }

                        let canonical = [l_lo, l_mid, l_hi];
                        assert_eq!(state.view().late_notifications(job), &canonical);

                        let mut ascending_log = state.event_log().accepted().to_vec();
                        let len = ascending_log.len();
                        ascending_log[len - 3..].reverse();
                        let replayed = ExecutionState::replay(&ascending_log);
                        assert_eq!(
                            replayed.map(|s| s.view().late_notifications(job).to_vec()),
                            Ok(canonical.to_vec())
                        );
                    },
                );
                assert_eq!(checked, Some(()));
            }
        }

        mod reject_composite_entry {
            use symbiote_context::ContextId;
            use symbiote_event_log::{CausalRecord, EventId, Proposal};
            use symbiote_petri::{
                GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
            };

            use crate::domain::{
                CapabilityId, CompositeEntryRejectionReason, INITIAL_REVISION_ID, JobId,
                KernelToken, ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeInstanceId,
                ScopeOutputState, SessionId,
            };
            use crate::protocol::{Command, Fact};
            use crate::state::ExecutionState;

            type TestWorkflow = WorkflowNet<CapabilityId, GuardTag>;

            fn confluence_workflows() -> Option<(TestWorkflow, TestWorkflow)> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let p7 = PlaceId::const_new::<7>();
                let p8 = PlaceId::const_new::<8>();
                let p9 = PlaceId::const_new::<9>();
                let p10 = PlaceId::const_new::<10>();

                let inner_wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let child_wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3, p10, p8],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p5],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p6],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_composite(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None), InputPort::dependency(p9, None)],
                        vec![p7],
                        inner_wf.clone(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<5>(),
                        vec![InputPort::dependency(p8, None)],
                        vec![p9],
                        CapabilityId::const_new::<5>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<6>(),
                        vec![InputPort::dependency(p10, None)],
                        vec![p4],
                        CapabilityId::const_new::<6>(),
                    )
                    .ok(),
                )
                .and_then(|(((((t1, t2), t3), t4), t5), t6)| {
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
                        vec![t1, t2, t3, t4, t5, t6],
                    )
                    .ok()
                })
                .and_then(|net| WorkflowNet::try_new(net, p1, p5, vec![p6, p7]).ok())?;
                let parent_wf = Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    child_wf,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                Some((parent_wf, inner_wf))
            }

            fn apply_ev(
                state: &mut ExecutionState,
                contexts: &symbiote_context::ContextStore<u64>,
                seq: &mut u64,
                producer: u16,
                command: Command,
            ) -> Option<EventId> {
                *seq += 1;
                EventId::try_new(producer, *seq)
                    .ok()
                    .and_then(|eid| {
                        state.apply_with_contexts(Proposal::new(eid, command), contexts).ok()
                    })
                    .map(|accepted| accepted.id())
            }

            #[expect(
                clippy::too_many_arguments,
                reason = "test helper forwards all child job creation fields explicitly"
            )]
            fn run_child_job(
                state: &mut ExecutionState,
                contexts: &symbiote_context::ContextStore<u64>,
                seq: &mut u64,
                child_scope: ScopeInstanceId,
                job: JobId,
                transition: TransitionId,
                ctx: ContextId,
                expansion: Option<TestWorkflow>,
            ) -> Option<EventId> {
                let tag = GuardTag::const_new::<1>();
                let _ = apply_ev(
                    state,
                    contexts,
                    seq,
                    1,
                    Command::CreateJob {
                        scope: child_scope,
                        job,
                        transition,
                        selected_indices: vec![0],
                    },
                )?;
                let _ = apply_ev(
                    state,
                    contexts,
                    seq,
                    1,
                    Command::SubmitJob { job, deadline_epoch_ms: None },
                )?;
                let _ = apply_ev(state, contexts, seq, 2, Command::MarkRunning { job })?;
                apply_ev(
                    state,
                    contexts,
                    seq,
                    2,
                    Command::ReportSuccess {
                        job,
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: expansion,
                    },
                )
            }

            fn assert_confluent_tail(
                state: &ExecutionState,
                contexts: &symbiote_context::ContextStore<u64>,
                child_scope: ScopeInstanceId,
            ) {
                let accepted = state.event_log().accepted();
                let n = accepted.len();
                let prefix = &accepted[..n - 3];
                let ev_rej = accepted[n - 3].clone();
                let ev_exit = accepted[n - 2].clone();
                let ev_splice = accepted[n - 1].clone();

                for tail in [
                    [ev_exit.clone(), ev_rej.clone(), ev_splice.clone()],
                    [ev_rej.clone(), ev_splice.clone(), ev_exit.clone()],
                ] {
                    let mut perm = prefix.to_vec();
                    perm.extend(tail);
                    let replayed = ExecutionState::replay_with_contexts(&perm, contexts).ok();
                    assert!(replayed.is_some());
                    if let Some(replayed_state) = replayed {
                        assert_eq!(
                            replayed_state.view().scope_rollup(),
                            state.view().scope_rollup()
                        );
                        assert_eq!(
                            replayed_state.view().scope_marking(child_scope),
                            state.view().scope_marking(child_scope)
                        );
                        assert_eq!(
                            replayed_state.view().scope_workflow(child_scope),
                            state.view().scope_workflow(child_scope)
                        );
                        assert_eq!(
                            replayed_state.view().scope_output_state(child_scope),
                            Some(ScopeOutputState::Returned)
                        );
                        assert_eq!(
                            replayed_state.view().scope_rollup()[1].drain_state,
                            ScopeDrainState::Active
                        );
                    }
                }

                let mut invalid = prefix.to_vec();
                invalid.extend([ev_splice, ev_rej, ev_exit]);
                assert!(ExecutionState::replay_with_contexts(&invalid, contexts).is_err());
            }

            struct ConfluenceFixture {
                state: ExecutionState,
                contexts: symbiote_context::ContextStore<u64>,
                seq: u64,
                ctx_left: ContextId,
                ctx_right: ContextId,
                enter_ev: EventId,
                left_ok: EventId,
                right_ok: EventId,
                splice_res: EventId,
            }

            fn setup_confluence_state(child_scope: ScopeInstanceId) -> Option<ConfluenceFixture> {
                let (parent_wf, splice_wf) = confluence_workflows()?;
                let mut contexts = symbiote_context::ContextStore::<u64>::new();
                let ctx = contexts.intern(symbiote_context::Context::empty()).ok()?;
                let ctx_left = symbiote_context::Context::try_new((1u64..=129).collect())
                    .ok()
                    .and_then(|c| contexts.intern(c).ok())?;
                let ctx_right = symbiote_context::Context::try_new((1001u64..=1128).collect())
                    .ok()
                    .and_then(|c| contexts.intern(c).ok())?;
                let tag = GuardTag::const_new::<1>();
                let mut state = ExecutionState::new();
                let mut seq = 0u64;

                let _ = apply_ev(
                    &mut state,
                    &contexts,
                    &mut seq,
                    1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: parent_wf,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                )?;
                let enter_ev = apply_ev(
                    &mut state,
                    &contexts,
                    &mut seq,
                    1,
                    Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: ctx,
                    },
                )?;
                let _ = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    ctx,
                    None,
                )?;
                let _ = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    ctx,
                    None,
                )?;
                let splice_res = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<3>(),
                    ctx,
                    Some(splice_wf),
                )?;
                let left_ok = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<5>(),
                    TransitionId::const_new::<6>(),
                    ctx_left,
                    None,
                )?;
                let right_ok = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<4>(),
                    TransitionId::const_new::<5>(),
                    ctx_right,
                    None,
                )?;
                Some(ConfluenceFixture {
                    state,
                    contexts,
                    seq,
                    ctx_left,
                    ctx_right,
                    enter_ev,
                    left_ok,
                    right_ok,
                    splice_res,
                })
            }

            #[test]
            fn tracks_structural_readers_and_replays_confluently_across_causal_linearizations() {
                let child_scope = ScopeInstanceId::const_new::<2>();
                let checked = setup_confluence_state(child_scope).and_then(|mut fixture| {
                    let tag = GuardTag::const_new::<1>();

                    fixture.seq += 1;
                    let rej_id = EventId::try_new(4, fixture.seq).ok()?;
                    let rej_accepted = fixture
                        .state
                        .apply_with_contexts(
                            Proposal::new(
                                rej_id,
                                Command::RejectCompositeEntry {
                                    parent_scope: child_scope,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                                },
                            ),
                            &fixture.contexts,
                        )
                        .ok()?;
                    assert_eq!(
                        rej_accepted.payload(),
                        &Fact::CompositeEntryRejected {
                            parent_scope: child_scope,
                            parent_revision: INITIAL_REVISION_ID,
                            transition: TransitionId::const_new::<4>(),
                            consumed_tokens: vec![
                                KernelToken::new(fixture.left_ok, fixture.ctx_left, tag),
                                KernelToken::new(fixture.right_ok, fixture.ctx_right, tag),
                            ],
                            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            causes: vec![fixture.left_ok, fixture.right_ok, fixture.enter_ev],
                        }
                    );
                    let rej_ev = rej_accepted.id();

                    let _ = apply_ev(
                        &mut fixture.state,
                        &fixture.contexts,
                        &mut fixture.seq,
                        3,
                        Command::ExitComposite { child_scope, exit_token_index: 0 },
                    )?;
                    fixture.seq += 1;
                    let splice_id = EventId::try_new(5, fixture.seq).ok()?;
                    let splice_accepted = fixture
                        .state
                        .apply_with_contexts(
                            Proposal::new(
                                splice_id,
                                Command::AdmitSplice {
                                    scope: child_scope,
                                    source_result_event: fixture.splice_res,
                                    new_revision: RevisionId::const_new::<2>(),
                                },
                            ),
                            &fixture.contexts,
                        )
                        .ok()?;
                    assert!(splice_accepted.payload().causes().contains(&rej_ev));

                    assert_confluent_tail(&fixture.state, &fixture.contexts, child_scope);
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal, Refusal};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::ExecutionState;
    use crate::domain::{CapabilityId, JobId, ROOT_SCOPE_ID, SessionId};
    use crate::protocol::{Command, KernelError};

    fn check_replay_round_trip(session_raw: u64, job_raw: u64, ctx_raw: u64, tag_raw: u16) {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let cap = CapabilityId::const_new::<1>();
        let wf = Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
        let ids = SessionId::try_new(session_raw)
            .ok()
            .zip(JobId::try_new(job_raw).ok())
            .zip(ContextId::try_new(ctx_raw).ok())
            .zip(GuardTag::try_new(tag_raw).ok());
        let events = EventId::try_new(1, 1)
            .ok()
            .zip(EventId::try_new(1, 2).ok())
            .zip(EventId::try_new(1, 3).ok())
            .zip(EventId::try_new(1, 4).ok())
            .zip(EventId::try_new(1, 5).ok());
        let checked = wf.zip(ids.zip(events)).map(
            |(wf, ((((session, job), ctx), tag), ((((e1, e2), e3), e4), e5)))| {
                let mut state = ExecutionState::new();
                assert!(
                    state
                        .apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session,
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            e3,
                            Command::SubmitJob { job, deadline_epoch_ms: None }
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().admission_count(), 1);
                assert!(state.apply(Proposal::new(e4, Command::MarkRunning { job })).is_ok());
                assert_eq!(state.view().admission_count(), 1);
                assert!(
                    state
                        .apply(Proposal::new(
                            e5,
                            Command::ReportSuccess {
                                job,
                                outcome: tag,
                                output_context_id: ctx,
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().admission_count(), 0);
                assert!(state.view().is_root_exited());
                assert_eq!(ExecutionState::replay(state.event_log().accepted()), Ok(state));
            },
        );
        assert_eq!(checked, Some(()));
    }

    proptest! {
        #[test]
        fn replay_reproduces_identical_state_across_random_ids(
            session_raw in 1u64..=10_000,
            job_raw in 1u64..=10_000,
            ctx_raw in 1u64..=10_000,
            tag_raw in 1u16..=1024,
        ) {
            check_replay_round_trip(session_raw, job_raw, ctx_raw, tag_raw);
        }
    }

    pub(super) mod execution_state {
        use super::*;

        mod apply_with_persist {
            use super::*;

            proptest! {
                #[test]
                fn failed_persist_always_preserves_exact_pre_call_state(
                    session_raw in 1u64..=10_000,
                    seq in 1u64..=10_000,
                    valid_command in any::<bool>(),
                    fail_persist in any::<bool>(),
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(session), Ok(eid)) = (
                        wf,
                        SessionId::try_new(session_raw),
                        EventId::try_new(1, seq),
                    ) {
                        let mut state = ExecutionState::new();
                        let before = state.clone();
                        let command = if valid_command {
                            Command::StartSession {
                                session,
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            }
                        } else {
                            Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None }
                        };
                        let res = state.apply_with_persist(
                            Proposal::new(eid, command),
                            |_| if fail_persist { Err(()) } else { Ok(()) },
                        );
                        if fail_persist {
                            prop_assert_eq!(res, Err(()));
                            prop_assert_eq!(state, before);
                        } else if valid_command {
                            prop_assert!(matches!(res, Ok(Ok(_))));
                            prop_assert_eq!(state.view().session_id(), Some(session));
                            let repeat = state.apply_with_persist(
                                Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None }),
                                |_| Err(()),
                            );
                            prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedAcceptedId(eid))));
                        } else {
                            prop_assert_eq!(
                                res,
                                Ok(Err(Refusal::DomainRejected(KernelError::SessionNotStarted)))
                            );
                            prop_assert!(state.event_log().contains_rejected(eid));
                            let repeat = state.apply_with_persist(
                                Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None }),
                                |_| Err(()),
                            );
                            prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedRejectedId(eid))));
                        }
                    }
                }
            }
        }

        mod apply_with_contexts {
            use symbiote_context::{Context, ContextStore};

            use super::*;
            use crate::domain::ScopeInstanceId;

            proptest! {
                #[test]
                fn rejects_forged_and_missing_entry_contexts_across_random_items(
                    a in 0u32..=100,
                    b in 101u32..=200,
                    unrelated in 201u32..=300,
                    use_valid in any::<bool>(),
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let p3 = PlaceId::const_new::<3>();
                    let p4 = PlaceId::const_new::<4>();
                    let p5 = PlaceId::const_new::<5>();
                    let p6 = PlaceId::const_new::<6>();
                    let child = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<10>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    let parent = child.and_then(|child_wf| {
                        let t1 = Transition::try_atomic(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p1, None)],
                            vec![p2, p3],
                            CapabilityId::const_new::<1>(),
                        )
                        .ok()?;
                        let t2 = Transition::try_atomic(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p2, None)],
                            vec![p4],
                            CapabilityId::const_new::<2>(),
                        )
                        .ok()?;
                        let t3 = Transition::try_atomic(
                            TransitionId::const_new::<3>(),
                            vec![InputPort::dependency(p3, None)],
                            vec![p5],
                            CapabilityId::const_new::<3>(),
                        )
                        .ok()?;
                        let t4 = Transition::try_composite(
                            TransitionId::const_new::<4>(),
                            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                            vec![p6],
                            child_wf,
                        )
                        .ok()?;
                        PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                            .ok()
                            .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
                    });
                    let mut store = ContextStore::<u32>::new();
                    let ids = Context::try_new(vec![a])
                        .ok()
                        .and_then(|c| store.intern(c).ok())
                        .zip(Context::try_new(vec![a, b]).ok().and_then(|c| store.intern(c).ok()))
                        .zip(
                            Context::try_new(vec![a, unrelated])
                                .ok()
                                .and_then(|c| store.intern(c).ok()),
                        )
                        .zip(
                            Context::try_new(vec![a, b, unrelated])
                                .ok()
                                .and_then(|c| store.intern(c).ok()),
                        )
                        .zip(
                            Context::try_new(vec![unrelated])
                                .ok()
                                .and_then(|c| store.intern(c).ok()),
                        );
                    if let (Some(wf), Some(((((seed, left), right), joined), forged))) = (parent, ids) {
                        let tag = GuardTag::const_new::<1>();
                        let mut state = ExecutionState::new();
                        let mut seq = 1u64;
                        if let Ok(e1) = EventId::try_new(1, seq) {
                            let started = state.apply_with_contexts(
                                Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: seed,
                                        entry_outcome: tag, run_salt: None,
                                    },
                                ),
                                &store,
                            );
                            prop_assert!(started.is_ok());
                            for (job_raw, tid_raw, out_ctx) in
                                [(1u64, 1u16, seed), (2, 2, left), (3, 3, right)]
                            {
                                if let (Ok(job), Ok(tid)) =
                                    (JobId::try_new(job_raw), TransitionId::try_new(tid_raw))
                                {
                                    for cmd in [
                                        Command::CreateJob {
                                            scope: ROOT_SCOPE_ID,
                                            job,
                                            transition: tid,
                                            selected_indices: vec![0],
                                        },
                                        Command::SubmitJob { job, deadline_epoch_ms: None },
                                        Command::MarkRunning { job },
                                        Command::ReportSuccess {
                                            job,
                                            outcome: tag,
                                            output_context_id: out_ctx,
                                            proposed_expansion: None,
                                        },
                                    ] {
                                        seq += 1;
                                        if let Ok(eid) = EventId::try_new(1, seq) {
                                            let applied = state.apply_with_contexts(
                                                Proposal::new(eid, cmd),
                                                &store,
                                            );
                                            prop_assert!(applied.is_ok());
                                        }
                                    }
                                }
                            }
                            seq += 1;
                            if let Ok(eid) = EventId::try_new(1, seq) {
                                let chosen = if use_valid { joined } else { forged };
                                let res = state.apply_with_contexts(
                                    Proposal::new(
                                        eid,
                                        Command::EnterComposite {
                                            parent_scope: ROOT_SCOPE_ID,
                                            child_scope: ScopeInstanceId::const_new::<2>(),
                                            transition: TransitionId::const_new::<4>(),
                                            selected_indices: vec![0, 0],
                                            entry_context_id: chosen,
                                        },
                                    ),
                                    &store,
                                );
                                if use_valid {
                                    prop_assert!(res.is_ok());
                                } else {
                                    prop_assert_eq!(
                                        res,
                                        Err(Refusal::DomainRejected(
                                            KernelError::CompositeEntryContextMismatch {
                                                expected: Some(joined),
                                                supplied: forged,
                                            }
                                        ))
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        mod apply_with_contexts_and_persist {
            use symbiote_context::{Context, ContextStore};

            use super::*;

            proptest! {
                #[test]
                fn failed_persist_preserves_exact_state_for_context_checked_commands(
                    session_raw in 1u64..=10_000,
                    seq in 1u64..=10_000,
                    present_context in any::<bool>(),
                    fail_persist in any::<bool>(),
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    let mut store = ContextStore::<u32>::new();
                    let interned = store.intern(Context::empty()).ok();
                    if let (Some(wf), Some(ctx_id), Ok(session), Ok(eid)) = (
                        wf,
                        interned,
                        SessionId::try_new(session_raw),
                        EventId::try_new(1, seq),
                    ) {
                        let mut state = ExecutionState::new();
                        let before = state.clone();
                        let target_ctx = if present_context { ctx_id } else { ContextId::const_new::<99>() };
                        let cmd = Command::StartSession {
                            session,
                            workflow: wf,
                            initial_context_id: target_ctx,
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        };
                        let res = state.apply_with_contexts_and_persist(
                            Proposal::new(eid, cmd),
                            &store,
                            |_| if fail_persist { Err(()) } else { Ok(()) },
                        );
                        if fail_persist {
                            prop_assert_eq!(res, Err(()));
                            prop_assert_eq!(state, before);
                        } else if present_context {
                            prop_assert!(matches!(res, Ok(Ok(_))));
                            let repeat = state.apply_with_contexts_and_persist(
                                Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None }),
                                &store,
                                |_| Err(()),
                            );
                            prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedAcceptedId(eid))));
                        } else {
                            prop_assert_eq!(
                                res,
                                Ok(Err(Refusal::DomainRejected(KernelError::MissingContext(target_ctx))))
                            );
                            let repeat = state.apply_with_contexts_and_persist(
                                Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None }),
                                &store,
                                |_| Err(()),
                            );
                            prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedRejectedId(eid))));
                        }
                    }
                }
            }
        }

        mod replay_with_contexts {
            use symbiote_context::{Context, ContextStore};

            use super::*;
            use crate::domain::ScopeInstanceId;

            proptest! {
                #[test]
                fn accepts_valid_zero_port_replay_and_rejects_forged_context(
                    val in 1u32..=1_000,
                    forge in any::<bool>(),
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let child = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<10>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    let wf = child.and_then(|child_wf| {
                        Transition::try_composite(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::control(p1, None)],
                            vec![p2],
                            child_wf,
                        )
                        .ok()
                        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
                    });
                    let mut store = ContextStore::<u32>::new();
                    let seed = Context::try_new(vec![val]).ok().and_then(|c| store.intern(c).ok());
                    let empty = store.intern(Context::empty()).ok();
                    if let (Some(wf), Some(seed), Some(empty), Ok(e1), Ok(e2)) =
                        (wf, seed, empty, EventId::try_new(1, 1), EventId::try_new(1, 2))
                    {
                        let mut state = ExecutionState::new();
                        let s1 = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: seed,
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ));
                        let entry_id = if forge { seed } else { empty };
                        let s2 = state.apply(Proposal::new(
                            e2,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                                entry_context_id: entry_id,
                            },
                        ));
                        prop_assert!(s1.is_ok() && s2.is_ok());
                        let replayed =
                            ExecutionState::replay_with_contexts(state.event_log().accepted(), &store);
                        if forge {
                            prop_assert_eq!(
                                replayed,
                                Err(KernelError::CompositeEntryContextMismatch {
                                    expected: Some(empty),
                                    supplied: seed,
                                })
                            );
                        } else {
                            prop_assert_eq!(replayed, Ok(state));
                        }
                    }
                }

                #[test]
                fn accepts_job_output_if_and_only_if_prefix_of_derived_input(
                    input_items in proptest::collection::vec(0u16..=8, 0..=6),
                    output_items in proptest::collection::vec(0u16..=8, 0..=8),
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let wf = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    let mut store = ContextStore::<u16>::new();
                    let input_ctx = Context::try_new(input_items.clone())
                        .ok()
                        .and_then(|c| store.intern(c).ok());
                    let output_ctx = Context::try_new(output_items.clone())
                        .ok()
                        .and_then(|c| store.intern(c).ok());
                    if let (Some(wf), Some(in_id), Some(out_id)) = (wf, input_ctx, output_ctx) {
                        let tag = GuardTag::const_new::<1>();
                        let job = JobId::const_new::<1>();
                        let mut checked_state = ExecutionState::new();
                        let mut unchecked_state = ExecutionState::new();
                        let setup = [
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: in_id,
                                entry_outcome: tag, run_salt: None,
                            },
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                            Command::SubmitJob { job, deadline_epoch_ms: None },
                            Command::MarkRunning { job },
                        ];
                        for (idx, cmd) in setup.into_iter().enumerate() {
                            if let Ok(eid) = EventId::try_new(1, (idx as u64) + 1) {
                                prop_assert!(
                                    checked_state
                                        .apply_with_contexts(Proposal::new(eid, cmd.clone()), &store)
                                        .is_ok()
                                );
                                prop_assert!(unchecked_state.apply(Proposal::new(eid, cmd)).is_ok());
                            }
                        }
                        if let Ok(e5) = EventId::try_new(1, 5) {
                            let report = Command::ReportSuccess {
                                job,
                                outcome: tag,
                                output_context_id: out_id,
                                proposed_expansion: None,
                            };
                            let apply_res = checked_state
                                .apply_with_contexts(Proposal::new(e5, report.clone()), &store);
                            prop_assert!(unchecked_state.apply(Proposal::new(e5, report)).is_ok());
                            let replay_res = ExecutionState::replay_with_contexts(
                                unchecked_state.event_log().accepted(),
                                &store,
                            );
                            if output_items.starts_with(&input_items) {
                                prop_assert!(apply_res.is_ok());
                                prop_assert_eq!(replay_res, Ok(checked_state));
                            } else {
                                prop_assert_eq!(
                                    apply_res,
                                    Err(Refusal::DomainRejected(
                                        KernelError::JobOutputNotMonotonic {
                                            job,
                                            output_context_id: out_id,
                                        }
                                    ))
                                );
                                prop_assert_eq!(
                                    replay_res,
                                    Err(KernelError::JobOutputNotMonotonic {
                                        job,
                                        output_context_id: out_id,
                                    })
                                );
                            }
                        }
                    }
                }
            }
        }

        mod replay_with_contexts_and_max_events {
            use symbiote_context::{Context, ContextStore};

            use super::*;

            proptest! {
                #[test]
                fn enforces_capacity_and_context_presence_across_bounds(
                    max_events in 0usize..=4,
                    present in any::<bool>(),
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    let mut store = ContextStore::<u32>::new();
                    let ctx = store.intern(Context::empty()).ok();
                    if let (Some(wf), Some(ctx), Ok(e1), Ok(e2)) =
                        (wf, ctx, EventId::try_new(1, 1), EventId::try_new(1, 2))
                    {
                        let mut state = ExecutionState::with_max_events(max_events.max(2));
                        let s1 = state.apply_with_contexts(
                            Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ctx,
                                    entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                                },
                            ),
                            &store,
                        );
                        let s2 = state.apply_with_contexts(
                            Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<1>(),
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ),
                            &store,
                        );
                        prop_assert!(s1.is_ok() && s2.is_ok());
                        let replay_store = if present { store } else { ContextStore::new() };
                        let replayed = ExecutionState::replay_with_contexts_and_max_events(
                            state.event_log().accepted(),
                            &replay_store,
                            max_events,
                        );
                        if !present {
                            prop_assert_eq!(replayed, Err(KernelError::MissingContext(ctx)));
                        } else if max_events < 2 {
                            let expected_id = state.event_log().accepted()[max_events].id();
                            prop_assert_eq!(replayed, Err(KernelError::ReplayLogMismatch(expected_id)));
                        } else {
                            prop_assert_eq!(replayed, Ok(state));
                        }
                    }
                }

                #[test]
                fn checked_state_matches_unchecked_replay_under_swapped_or_partial_stores(
                    root_empty in any::<bool>(),
                    swap_longer in any::<bool>(),
                    omit_root in any::<bool>(),
                ) {
                    let tag = GuardTag::const_new::<1>();
                    let p_entry = PlaceId::const_new::<1>();
                    let p_left = PlaceId::const_new::<2>();
                    let p_right = PlaceId::const_new::<3>();
                    let p_left_done = PlaceId::const_new::<4>();
                    let p_right_done = PlaceId::const_new::<5>();
                    let p_exit = PlaceId::const_new::<6>();
                    let wf = PetriNet::try_new(
                        vec![p_entry, p_left, p_right, p_left_done, p_right_done, p_exit],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p_entry, None)],
                                vec![p_left, p_right],
                                CapabilityId::const_new::<1>(),
                            )
                            .ok(),
                            Transition::try_atomic(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p_left, None)],
                                vec![p_left_done],
                                CapabilityId::const_new::<2>(),
                            )
                            .ok(),
                            Transition::try_atomic(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p_right, None)],
                                vec![p_right_done],
                                CapabilityId::const_new::<3>(),
                            )
                            .ok(),
                            Transition::try_atomic(
                                TransitionId::const_new::<4>(),
                                vec![
                                    InputPort::dependency(p_left_done, None),
                                    InputPort::dependency(p_right_done, None),
                                ],
                                vec![p_exit],
                                CapabilityId::const_new::<4>(),
                            )
                            .ok(),
                        ]
                        .into_iter()
                        .flatten()
                        .collect(),
                    )
                    .ok()
                    .and_then(|net| WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok());
                    if let Some(wf) = wf {
                        let c1 = ContextId::const_new::<1>();
                        let c2 = ContextId::const_new::<2>();
                        let root_items: Vec<u8> = if root_empty { vec![] } else { vec![1] };
                        let mut orig_sib = root_items.clone();
                        orig_sib.push(2);
                        let mut alt_sib = orig_sib.clone();
                        if swap_longer {
                            alt_sib.push(3);
                        }
                        if let (Ok(ctx_root), Ok(ctx_orig), Ok(ctx_alt)) = (
                            Context::try_new(root_items),
                            Context::try_new(orig_sib),
                            Context::try_new(alt_sib),
                        ) && let Ok(orig_store) =
                            ContextStore::from_entries([(c1, ctx_root.clone()), (c2, ctx_orig)])
                        {
                            let mut checked_state = ExecutionState::new();
                            let cmds = [
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: c1,
                                    entry_outcome: tag,
                                    run_salt: None,
                                },
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<1>(),
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                                Command::SubmitJob {
                                    job: JobId::const_new::<1>(),
                                    deadline_epoch_ms: None,
                                },
                                Command::MarkRunning { job: JobId::const_new::<1>() },
                                Command::ReportSuccess {
                                    job: JobId::const_new::<1>(),
                                    outcome: tag,
                                    output_context_id: c1,
                                    proposed_expansion: None,
                                },
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<2>(),
                                    transition: TransitionId::const_new::<2>(),
                                    selected_indices: vec![0],
                                },
                                Command::SubmitJob {
                                    job: JobId::const_new::<2>(),
                                    deadline_epoch_ms: None,
                                },
                                Command::MarkRunning { job: JobId::const_new::<2>() },
                                Command::ReportSuccess {
                                    job: JobId::const_new::<2>(),
                                    outcome: tag,
                                    output_context_id: c2,
                                    proposed_expansion: None,
                                },
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<3>(),
                                    transition: TransitionId::const_new::<3>(),
                                    selected_indices: vec![0],
                                },
                                Command::SubmitJob {
                                    job: JobId::const_new::<3>(),
                                    deadline_epoch_ms: None,
                                },
                                Command::MarkRunning { job: JobId::const_new::<3>() },
                                Command::ReportSuccess {
                                    job: JobId::const_new::<3>(),
                                    outcome: tag,
                                    output_context_id: c2,
                                    proposed_expansion: None,
                                },
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<4>(),
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                },
                            ];
                            for (idx, cmd) in cmds.into_iter().enumerate() {
                                if let Ok(eid) = EventId::try_new(1, (idx + 1) as u64) {
                                    drop(
                                        checked_state
                                            .apply_with_contexts(Proposal::new(eid, cmd), &orig_store),
                                    );
                                }
                            }
                            let alt_entries = if omit_root {
                                vec![(c2, ctx_alt)]
                            } else {
                                vec![(c1, ctx_root), (c2, ctx_alt)]
                            };
                            if let (Ok(alt_store), Ok(unchecked_state)) = (
                                ContextStore::from_entries(alt_entries),
                                ExecutionState::replay(checked_state.event_log().accepted()),
                            ) {
                                prop_assert_eq!(
                                    checked_state
                                        .derive_effective_input(JobId::const_new::<4>(), &alt_store),
                                    unchecked_state
                                        .derive_effective_input(JobId::const_new::<4>(), &alt_store)
                                );
                            }
                        }
                    }
                }

                #[test]
                fn oversized_fan_in_byte_limit_fails_with_zero_clones_across_branch_sizes(
                    branch_bytes in prop_oneof![
                        0usize..=1024,
                        (symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 - 2)
                            ..=(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                    ],
                ) {
                    use core::hash::{Hash, Hasher};
                    use core::sync::atomic::{AtomicUsize, Ordering};
                    use std::sync::Arc;

                    use symbiote_context::{ContextItemBytes, MAX_CONTEXT_TOTAL_BYTES};

                    #[derive(Debug)]
                    struct PropCounted {
                        bytes: usize,
                        clones: Arc<AtomicUsize>,
                    }

                    impl Clone for PropCounted {
                        fn clone(&self) -> Self {
                            let _ = self.clones.fetch_add(1, Ordering::Relaxed);
                            Self { bytes: self.bytes, clones: Arc::clone(&self.clones) }
                        }
                    }

                    impl PartialEq for PropCounted {
                        fn eq(&self, other: &Self) -> bool {
                            self.bytes == other.bytes
                        }
                    }

                    impl Eq for PropCounted {}

                    impl Hash for PropCounted {
                        fn hash<H: Hasher>(&self, state: &mut H) {
                            self.bytes.hash(state);
                        }
                    }

                    impl ContextItemBytes for PropCounted {
                        fn context_item_bytes(&self) -> usize {
                            self.bytes
                        }
                    }

                    let clones = Arc::new(AtomicUsize::new(0));
                    let mut store = ContextStore::<PropCounted>::new();
                    if let (Ok(c1), Ok(c2)) = (
                        store.intern(Context::empty()),
                        store.intern(
                            Context::try_new(vec![PropCounted {
                                bytes: branch_bytes,
                                clones: Arc::clone(&clones),
                            }])
                            .ok()
                            .unwrap_or_else(Context::empty),
                        ),
                    ) && let Some(state) =
                        crate::state::tests::execution_state::apply_with_contexts::build_two_branch_join_state(
                            &store, c1, c2,
                        )
                    {
                        clones.store(0, Ordering::Relaxed);
                        let res = state.derive_effective_input(JobId::const_new::<4>(), &store);
                        if branch_bytes * 2 > MAX_CONTEXT_TOTAL_BYTES {
                            prop_assert_eq!(
                                res,
                                Err(KernelError::Context(
                                    symbiote_context::ContextError::ByteLimitExceeded
                                ))
                            );
                            prop_assert_eq!(clones.load(Ordering::Relaxed), 0);
                        } else {
                            prop_assert!(res.is_ok());
                            prop_assert_eq!(res.ok().map(|e| e.context().len()), Some(2));
                        }
                    }
                }
            }
        }

        mod restore_rejected {
            use super::*;

            proptest! {
                #[test]
                fn restores_disjoint_ids_and_rejects_accepted_conflicts(
                    accepted_seq in 1u64..=10_000,
                    conflict in any::<bool>(),
                    offset in 1u64..=10_000,
                ) {
                    let candidate_seq = if conflict { accepted_seq } else { accepted_seq + offset };
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let cap = CapabilityId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        cap,
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(acc_id), Ok(cand_id)) = (
                        wf,
                        EventId::try_new(1, accepted_seq),
                        EventId::try_new(1, candidate_seq),
                    ) {
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            acc_id,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ));
                        prop_assert!(started.is_ok());
                        if acc_id == cand_id {
                            prop_assert_eq!(
                                state.restore_rejected(cand_id),
                                Err(KernelError::EventIdConflict(cand_id))
                            );
                            prop_assert!(!state.event_log().contains_rejected(cand_id));
                        } else {
                            prop_assert_eq!(state.restore_rejected(cand_id), Ok(()));
                            prop_assert_eq!(state.restore_rejected(cand_id), Ok(()));
                            prop_assert!(state.event_log().contains_rejected(cand_id));
                            prop_assert_eq!(
                                state.apply(Proposal::new(
                                    cand_id,
                                    Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None },
                                )),
                                Err(Refusal::RepeatedRejectedId(cand_id))
                            );
                        }
                    }
                }

                #[test]
                fn returns_capacity_exceeded_at_rejected_cap(cap in 0usize..=4) {
                    let mut state = ExecutionState::with_max_events(cap);
                    for seq in 1..=u64::try_from(cap).unwrap_or(0) {
                        if let Ok(id) = EventId::try_new(1, seq) {
                            prop_assert_eq!(state.restore_rejected(id), Ok(()));
                            prop_assert_eq!(state.restore_rejected(id), Ok(()));
                        }
                    }
                    if let Ok(overflow) = EventId::try_new(1, u64::try_from(cap + 1).unwrap_or(1)) {
                        prop_assert_eq!(
                            state.restore_rejected(overflow),
                            Err(KernelError::EventLogCapacityExceeded)
                        );
                        prop_assert!(!state.event_log().contains_rejected(overflow));
                    }
                }
            }
        }
    }

    mod execution_view {
        use super::*;
        use crate::domain::ScopeInstanceId;

        mod scope_workflow {
            use super::*;

            proptest! {
                #[test]
                fn returns_some_only_for_installed_scope_ids(
                    cap_raw in 1u16..=1024,
                    query_root in any::<bool>(),
                    other_scope_raw in 2u64..=10_000,
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = CapabilityId::try_new(cap_raw)
                        .ok()
                        .and_then(|cap| {
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                cap,
                            )
                            .ok()
                        })
                        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(e1), Ok(other_scope)) = (
                        wf,
                        EventId::try_new(1, 1),
                        ScopeInstanceId::try_new(other_scope_raw),
                    ) {
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf.clone(),
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ));
                        prop_assert!(started.is_ok());
                        let view = state.view();
                        if query_root {
                            prop_assert_eq!(view.scope_workflow(ROOT_SCOPE_ID), Some(&wf));
                            prop_assert_eq!(
                                view.scope_output_state(ROOT_SCOPE_ID),
                                Some(crate::domain::ScopeOutputState::Pending)
                            );
                        } else {
                            prop_assert_eq!(view.scope_workflow(other_scope), None);
                            prop_assert_eq!(view.scope_output_state(other_scope), None);
                        }
                    }
                }
            }
        }

        fn prop_seed_sibling_continuation(
            first_cap_raw: u16,
            second_cap_raw: u16,
            ctx_b_raw: u64,
            tag_b_raw: u16,
        ) -> Option<(ExecutionState, EventId, CapabilityId, ContextId, GuardTag)> {
            let first_cap = CapabilityId::try_new(first_cap_raw).ok()?;
            let second_cap = CapabilityId::try_new(second_cap_raw).ok()?;
            let ctx_b = ContextId::try_new(ctx_b_raw).ok()?;
            let tag_b = GuardTag::try_new(tag_b_raw).ok()?;
            let (state, second_res) =
                crate::state::tests::execution_view::seed_sibling_continuation_state(
                    first_cap, second_cap, ctx_b, tag_b,
                )?;
            Some((state, second_res, second_cap, ctx_b, tag_b))
        }

        mod scope_continuations {
            use symbiote_petri::TransitionBody;

            use super::*;
            use crate::domain::RevisionId;

            proptest! {
                #[test]
                fn returns_continuation_workflow_for_root_and_empty_for_unknown_scope(
                    first_cap_raw in 10u16..=500,
                    second_cap_raw in 10u16..=500,
                    other_scope_raw in 2u64..=10_000,
                ) {
                    if let (Some((state, _, second_cap, _, _)), Ok(other_scope)) = (
                        prop_seed_sibling_continuation(first_cap_raw, second_cap_raw, 20, 1),
                        ScopeInstanceId::try_new(other_scope_raw),
                    ) {
                        let view = state.view();
                        let conts = view.scope_continuations(ROOT_SCOPE_ID);
                        prop_assert_eq!(conts.len(), 1);
                        prop_assert_eq!(conts[0].0, RevisionId::const_new::<3>());
                        let caps: Vec<CapabilityId> = conts[0]
                            .1
                            .net()
                            .transitions()
                            .iter()
                            .filter_map(|tr| match tr.body() {
                                TransitionBody::Atomic(cap) => Some(*cap),
                                TransitionBody::Composite(_) => None,
                            })
                            .collect();
                        prop_assert_eq!(caps, vec![second_cap]);
                        prop_assert!(view.scope_continuations(other_scope).is_empty());
                    }
                }
            }
        }

        mod scope_continuation_marking {
            use super::*;
            use crate::domain::{KernelToken, RevisionId};

            proptest! {
                #[test]
                fn returns_exact_forwarded_token_iff_matching_scope_and_revision(
                    ctx_b_raw in 10u64..=5_000,
                    tag_b_raw in 1u16..=1024,
                    query_rev_raw in 1u64..=10,
                    query_root in any::<bool>(),
                    other_scope_raw in 2u64..=10_000,
                ) {
                    if let (
                        Some((state, second_res, _, ctx_b, tag_b)),
                        Ok(query_rev),
                        Ok(other_scope),
                    ) = (
                        prop_seed_sibling_continuation(101, 102, ctx_b_raw, tag_b_raw),
                        RevisionId::try_new(query_rev_raw),
                        ScopeInstanceId::try_new(other_scope_raw),
                    ) {
                        let view = state.view();
                        let scope = if query_root { ROOT_SCOPE_ID } else { other_scope };
                        let marking = view.scope_continuation_marking(scope, query_rev);
                        let expected_some = query_root && query_rev == RevisionId::const_new::<3>();
                        prop_assert_eq!(marking.is_some(), expected_some);
                        if let Some(m) = marking {
                            let entry = view.scope_continuations(ROOT_SCOPE_ID)[0].1.entry();
                            prop_assert_eq!(
                                m.tokens_at(entry),
                                &[KernelToken::new(second_res, ctx_b, tag_b)]
                            );
                        }
                    }
                }
            }
        }

        mod pending_splice_admissibility {
            use super::*;
            use crate::domain::SpliceAdmissibility;

            proptest! {
                #[test]
                fn returns_none_for_unknown_scope_or_non_pending_event(
                    other_scope_raw in 2u64..=10_000,
                    non_pending_seq in 10u64..=10_000,
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(e1), Ok(e2), Ok(e3), Ok(e4), Ok(e5), Ok(other_ev), Ok(other_scope)) = (
                        wf,
                        EventId::try_new(1, 1),
                        EventId::try_new(1, 2),
                        EventId::try_new(1, 3),
                        EventId::try_new(1, 4),
                        EventId::try_new(1, 5),
                        EventId::try_new(1, non_pending_seq),
                        ScopeInstanceId::try_new(other_scope_raw),
                    ) {
                        let ctx = ContextId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let job = JobId::const_new::<1>();
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf.clone(),
                                initial_context_id: ctx,
                                entry_outcome: tag, run_salt: None,
                            },
                        ));
                        let created = state.apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ));
                        let submitted = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None }));
                        let running = state.apply(Proposal::new(e4, Command::MarkRunning { job }));
                        let succeeded = state.apply(Proposal::new(
                            e5,
                            Command::ReportSuccess {
                                job,
                                outcome: tag,
                                output_context_id: ctx,
                                proposed_expansion: Some(wf),
                            },
                        ));
                        prop_assert!(started.is_ok());
                        prop_assert!(created.is_ok());
                        prop_assert!(submitted.is_ok());
                        prop_assert!(running.is_ok());
                        prop_assert!(succeeded.is_ok());
                        let view = state.view();
                        prop_assert_eq!(
                            view.pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            Some(SpliceAdmissibility::Admissible)
                        );
                        prop_assert_eq!(view.pending_splice_admissibility(other_scope, e5), None);
                        prop_assert_eq!(view.pending_splice_admissibility(ROOT_SCOPE_ID, other_ev), None);
                    }
                }
            }
        }

        mod late_notifications {
            use std::collections::BTreeSet;

            use super::*;
            use crate::domain::FailureKind;

            proptest! {
                #[test]
                fn returns_canonical_event_id_order_across_arrival_permutations(
                    raw_late in prop::collection::vec((3u16..=500, 1u64..=10_000), 2..=6),
                ) {
                    // Keep distinct producers in generated arrival order so every
                    // permutation of the late notifications is causally valid.
                    let mut seen_producers = BTreeSet::new();
                    let arrival_ids: Vec<EventId> = raw_late
                        .into_iter()
                        .filter(|&(p, _)| seen_producers.insert(p))
                        .filter_map(|(p, s)| EventId::try_new(p, s).ok())
                        .collect();
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(e1), Ok(e2), Ok(e3), Ok(e4)) = (
                        wf,
                        EventId::try_new(1, 1),
                        EventId::try_new(1, 2),
                        EventId::try_new(1, 3),
                        EventId::try_new(2, 1),
                    ) {
                        let job = JobId::const_new::<1>();
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ));
                        let created = state.apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ));
                        let submitted = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None }));
                        let failed = state.apply(Proposal::new(
                            e4,
                            Command::ReportFailure { job, reason: FailureKind::TimedOut },
                        ));
                        prop_assert!(started.is_ok());
                        prop_assert!(created.is_ok());
                        prop_assert!(submitted.is_ok());
                        prop_assert!(failed.is_ok());
                        for &late_id in &arrival_ids {
                            let recorded = state.apply(Proposal::new(
                                late_id,
                                Command::RecordLateNotification {
                                    job,
                                    detail: "late".to_owned(),
                                },
                            ));
                            prop_assert!(recorded.is_ok());
                        }

                        let mut expected = arrival_ids;
                        expected.sort();
                        prop_assert_eq!(state.view().late_notifications(job), expected.as_slice());

                        let mut reversed = state.event_log().accepted().to_vec();
                        let tail_start = reversed.len() - expected.len();
                        reversed[tail_start..].reverse();
                        let replayed = ExecutionState::replay(&reversed);
                        prop_assert_eq!(
                            replayed.map(|s| s.view().late_notifications(job).to_vec()),
                            Ok(expected)
                        );
                    }
                }
            }
        }

        mod find_matching_indices_oracle {
            use std::collections::BTreeSet;

            use symbiote_petri::{GuardedToken, Marking};

            use super::super::super::find_matching_indices;
            use super::*;
            use crate::domain::KernelToken;

            fn brute_force_matching_indices(
                inputs: &[InputPort<GuardTag>],
                marking: &Marking<KernelToken>,
            ) -> Option<Vec<usize>> {
                fn dfs(
                    inputs: &[InputPort<GuardTag>],
                    marking: &Marking<KernelToken>,
                    port_idx: usize,
                    used: &mut BTreeSet<(PlaceId, usize)>,
                    chosen: &mut Vec<usize>,
                ) -> bool {
                    let Some(port) = inputs.get(port_idx) else {
                        return true;
                    };
                    let place = port.place();
                    for (token_idx, token) in marking.tokens_at(place).iter().enumerate() {
                        if used.contains(&(place, token_idx)) {
                            continue;
                        }
                        if let Some(guard) = port.guard()
                            && !token.matches_guard(guard)
                        {
                            continue;
                        }
                        let _ = used.insert((place, token_idx));
                        chosen.push(token_idx);
                        if dfs(inputs, marking, port_idx + 1, used, chosen) {
                            return true;
                        }
                        let _ = chosen.pop();
                        let _ = used.remove(&(place, token_idx));
                    }
                    false
                }

                let mut chosen = Vec::with_capacity(inputs.len());
                let mut used = BTreeSet::new();
                if dfs(inputs, marking, 0, &mut used, &mut chosen) { Some(chosen) } else { None }
            }

            proptest! {
                #[test]
                fn matches_brute_force_lexicographically_smallest_selection(
                    raw_tokens in prop::collection::vec((1u16..=3, 1u16..=3), 0..=8),
                    raw_ports in prop::collection::vec((1u16..=3, prop::option::of(1u16..=3), any::<bool>()), 1..=5),
                ) {
                    let ctx = ContextId::const_new::<1>();
                    let mut marking = Marking::empty();
                    for (idx, (raw_place, raw_tag)) in raw_tokens.into_iter().enumerate() {
                        if let (Ok(place), Ok(tag), Ok(eid)) = (
                            PlaceId::try_new(raw_place),
                            GuardTag::try_new(raw_tag),
                            EventId::try_new(1, (idx + 1) as u64),
                        ) {
                            marking.push(place, KernelToken::new(eid, ctx, tag));
                        }
                    }

                    let mut inputs = Vec::with_capacity(raw_ports.len());
                    for (raw_place, raw_guard, is_dep) in raw_ports {
                        if let Ok(place) = PlaceId::try_new(raw_place) {
                            let guard = raw_guard.and_then(|g| GuardTag::try_new(g).ok());
                            let port = if is_dep {
                                InputPort::dependency(place, guard)
                            } else {
                                InputPort::control(place, guard)
                            };
                            inputs.push(port);
                        }
                    }

                    prop_assert_eq!(
                        find_matching_indices(&inputs, &marking),
                        brute_force_matching_indices(&inputs, &marking)
                    );
                }
            }
        }
    }

    mod replay_depth {
        use symbiote_event_log::EventLog;

        use super::*;
        use crate::protocol::{Fact, KernelError};

        proptest! {
            #[test]
            fn rejects_substituted_accepted_event_with_inflated_causal_depth(
                extra_hops in 1usize..=5,
                session_raw in 1u64..=1_000,
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                if let (Some(wf), Ok(session), Ok(e1), Ok(e2), Ok(e3)) = (
                    wf,
                    SessionId::try_new(session_raw),
                    EventId::try_new(1, 1),
                    EventId::try_new(1, 2),
                    EventId::try_new(1, 3),
                ) {
                    let job = JobId::const_new::<1>();
                    let mut state = ExecutionState::new();
                    let s1 = state.apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session,
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        },
                    ));
                    let s2 = state.apply(Proposal::new(
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ));
                    let s3 = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None }));
                    prop_assert!(s1.is_ok() && s2.is_ok() && s3.is_ok());

                    let valid = state.event_log().accepted();
                    let mut alt: EventLog<Fact> = EventLog::new();
                    let a1 = alt.admit(
                        Proposal::new(e1, valid[0].payload().clone()),
                        |_, _| Ok::<(), ()>(()),
                    );
                    prop_assert!(a1.is_ok());
                    let mut prev = e1;
                    for hop in 0..extra_hops {
                        if let Ok(hop_id) = EventId::try_new(2, (hop + 1) as u64) {
                            let admitted = alt.admit(
                                Proposal::new(
                                    hop_id,
                                    Fact::LateNotificationRecorded {
                                        job,
                                        detail: "hop".to_owned(),
                                        causes: vec![prev],
                                    },
                                ),
                                |_, _| Ok::<(), ()>(()),
                            );
                            prop_assert!(admitted.is_ok());
                            prev = hop_id;
                        }
                    }
                    let a2 = alt.admit(
                        Proposal::new(
                            e2,
                            Fact::LateNotificationRecorded {
                                job,
                                detail: "deep-create".to_owned(),
                                causes: vec![prev],
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    );
                    prop_assert!(a2.is_ok());
                    let tampered = alt.admit(
                        Proposal::new(e3, valid[2].payload().clone()),
                        |_, _| Ok::<(), ()>(()),
                    );
                    if let Ok(tampered_submit) = tampered {
                        prop_assert_ne!(tampered_submit.depth(), valid[2].depth());
                        let history = [valid[0].clone(), valid[1].clone(), tampered_submit];
                        prop_assert_eq!(
                            ExecutionState::replay(&history),
                            Err(KernelError::ReplayLogMismatch(e3))
                        );
                    }
                }
            }

            #[test]
            fn replay_with_max_events_enforces_and_preserves_capacity(
                max_events in 0usize..=8,
                session_raw in 1u64..=1_000,
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                if let (Some(wf), Ok(session), Ok(e1), Ok(e2), Ok(e3)) = (
                    wf,
                    SessionId::try_new(session_raw),
                    EventId::try_new(1, 1),
                    EventId::try_new(1, 2),
                    EventId::try_new(1, 3),
                ) {
                    let job = JobId::const_new::<1>();
                    let mut state = ExecutionState::with_max_events(max_events.max(3));
                    let s1 = state.apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session,
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        },
                    ));
                    let s2 = state.apply(Proposal::new(
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ));
                    let s3 = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None }));
                    prop_assert!(s1.is_ok() && s2.is_ok() && s3.is_ok());

                    let events = state.event_log().accepted();
                    let replayed = ExecutionState::replay_with_max_events(events, max_events);
                    if max_events < events.len() {
                        let expected_fail_id = events[max_events].id();
                        prop_assert_eq!(replayed, Err(KernelError::ReplayLogMismatch(expected_fail_id)));
                    } else {
                        prop_assert_eq!(replayed.as_ref().map(|s| s.event_log().max_events()), Ok(max_events));
                        prop_assert_eq!(replayed, Ok(state));
                    }
                }
            }
        }
    }
}
