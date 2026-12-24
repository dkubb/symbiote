//! Witnessed transition authority, replay-derived `ExecutionState`, and read-only `ExecutionView`.

mod apply;
mod context_join;
mod matching;
mod model;
mod replay;
mod validate;
mod view;

use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_context::{ContextId, ContextItemBytes, ContextStore, EffectiveInput};
use symbiote_event_log::{Accepted, EventCapacity, EventId, EventLog, Proposal, Refusal};
use symbiote_petri::{GuardTag, WorkflowNet};

pub use self::view::ExecutionView;

#[cfg(test)]
use self::context_join::{
    BorrowedSliceJoin, has_distinct_dependency_contexts, join_slices_with_verified_contributions,
    single_dependency_context_id, try_provenance_join_slices,
};
#[cfg(test)]
use self::matching::find_matching_indices;
#[cfg(test)]
use self::model::SortedEventIds;
use self::model::{
    JobState, PendingExpansion, ScopeState, SessionState, TokenLineage, TransitionEffect,
    ValidatedTransition, ValidationMode, VerifiedContributions,
};
use crate::domain::{
    CapabilityId, CoordinatorSteeringState, INITIAL_REVISION_ID, JobId, PendingSteeringGuidance,
    RevisionId, ScopeInstanceId, SessionId,
};
use crate::protocol::{Command, Fact, KernelError};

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

/// Pure, replay-derived execution authority for one or more concurrent Symbiote `Session`s
/// threaded through a shared colored `WorkflowNet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionState {
    log: EventLog<Fact>,
    first_session: Option<SessionId>,
    root_start_event: Option<EventId>,
    root_initial_workflow: Option<WorkflowNet<CapabilityId, GuardTag>>,
    sessions: BTreeMap<SessionId, SessionState>,
    context_to_session: BTreeMap<ContextId, SessionId>,
    highest_revision: RevisionId,
    latest_revision_event: Option<EventId>,
    scopes: BTreeMap<ScopeInstanceId, ScopeState>,
    jobs: BTreeMap<JobId, JobState>,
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
            first_session: None,
            root_start_event: None,
            root_initial_workflow: None,
            sessions: BTreeMap::new(),
            context_to_session: BTreeMap::new(),
            highest_revision: INITIAL_REVISION_ID,
            latest_revision_event: None,
            scopes: BTreeMap::new(),
            jobs: BTreeMap::new(),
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
            first_session: None,
            root_start_event: None,
            root_initial_workflow: None,
            sessions: BTreeMap::new(),
            context_to_session: BTreeMap::new(),
            highest_revision: INITIAL_REVISION_ID,
            latest_revision_event: None,
            scopes: BTreeMap::new(),
            jobs: BTreeMap::new(),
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
}

#[cfg(test)]
#[path = "../tests/unit/state.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/state.rs"]
mod proptests;
