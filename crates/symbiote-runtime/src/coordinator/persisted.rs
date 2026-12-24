//! Atomic store-backed state wrapper enforcing persistence before in-memory mutation.

use core::hash::Hash;

use symbiote_context::{ContextItemBytes, ContextStore, EffectiveInput};
use symbiote_event_log::{Accepted, EventId, Proposal, Refusal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, ExecutionView, Fact, JobId, KernelError,
};

use super::reconcile::next_cursor_for;
use super::{ReportRefusalReason, RuntimeError};
use crate::domain::{JobReportCursor, JobReportSeq};
use crate::event_store::{AcceptedReportMetadata, EventLogStore, StoreError};
use crate::refusal_limit::RefusalRoom;
use crate::worker::WorkerReport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreshStoreCheck {
    Unchecked,
    VerifiedEmptyOrRecovered,
    PreexistingHistoryDetected,
}

/// Atomic persistence boundary coupling [`ExecutionState`] with [`EventLogStore`].
///
/// Keeping `state` and `store` private inside this module prevents
/// `Coordinator` methods from mutating `ExecutionState` unless the
/// corresponding `EventLogStore` write succeeds first.
#[derive(Debug)]
pub(super) struct PersistedState<S> {
    state: ExecutionState,
    store: S,
    fresh_store_check: FreshStoreCheck,
}

impl<S> PersistedState<S> {
    #[inline]
    #[must_use]
    pub(super) const fn new(store: S) -> Self {
        Self { state: ExecutionState::new(), store, fresh_store_check: FreshStoreCheck::Unchecked }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) const fn with_max_events(
        store: S,
        max_events: symbiote_event_log::EventCapacity,
    ) -> Self {
        Self {
            state: ExecutionState::with_max_events(max_events),
            store,
            fresh_store_check: FreshStoreCheck::Unchecked,
        }
    }

    #[inline]
    #[must_use]
    pub(super) const fn view(&self) -> ExecutionView<'_> {
        self.state.view()
    }

    #[inline]
    #[must_use]
    pub(super) const fn store(&self) -> &S {
        &self.store
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) const fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    pub(super) fn derive_effective_input<Item: Clone + Eq + ContextItemBytes>(
        &self,
        job: JobId,
        contexts: &ContextStore<Item>,
    ) -> Result<EffectiveInput<CapabilityId, Item>, KernelError> {
        self.state.derive_effective_input(job, contexts)
    }
}

/// Permission to let the worker forget one report.
///
/// Only [`PersistedState`] gives one, after the store took what is kept of the report.
/// Three cases store nothing. A refusal for an [`EventId`] that the log already knows is
/// final without a record. A report without a sequence number has no cursor, so when it
/// is dropped, or is found in the log, there is nothing left to write.
#[must_use]
pub(super) struct Settled(());

pub(super) enum PersistedOutcome {
    Accepted(Accepted<Fact>, Settled),
    Refused {
        id: EventId,
        reason: ReportRefusalReason,
        settled: Settled,
    },
    /// The log has no room for the event or its refusal, so nothing was stored.
    CapacityExceeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PersistErrorOrigin {
    AcceptedJobSucceeded,
    AcceptedCompositeEntered,
    /// The command was refused for this typed reason, and the store had no room for it.
    RefusalWithoutRoom(ReportRefusalReason),
    Other,
}

pub(super) fn refusal_persist_error_origin(
    err: &StoreError,
    refusal: &Refusal<KernelError>,
) -> PersistErrorOrigin {
    if err.is_refusals_full()
        && let Some(reason) = ReportRefusalReason::try_from_refusal(refusal.clone())
    {
        PersistErrorOrigin::RefusalWithoutRoom(reason)
    } else {
        PersistErrorOrigin::Other
    }
}

pub(super) fn map_restore_rejected_error(err: KernelError) -> RuntimeError {
    match err {
        KernelError::EventLogCapacityExceeded => RuntimeError::EventLogCapacityExceeded,
        KernelError::EventIdConflict(id) => RuntimeError::SnapshotConflict(id),
        other => RuntimeError::Kernel(other),
    }
}

fn restore_rejected_ids(
    state: &mut ExecutionState,
    rejected: &[EventId],
) -> Result<(), RuntimeError> {
    for &rejected_id in rejected {
        if let Err(err) = state.restore_rejected(rejected_id) {
            return Err(map_restore_rejected_error(err));
        }
    }
    Ok(())
}

impl<S: EventLogStore> PersistedState<S> {
    pub(super) fn ensure_empty_store_for_fresh_start(&self) -> Result<(), RuntimeError> {
        if self.fresh_store_check == FreshStoreCheck::PreexistingHistoryDetected {
            return Err(RuntimeError::StoreNotEmpty);
        }
        let log = self.state.view().event_log();
        if log.is_empty() {
            let snapshot = self.store.load_snapshot().map_err(RuntimeError::Store)?;
            if !snapshot.accepted.is_empty()
                || snapshot.rejected.iter().any(|id| !log.rejected().contains(id))
            {
                return Err(RuntimeError::StoreNotEmpty);
            }
        }
        Ok(())
    }

    pub(super) fn replay_store<Item: Clone + Eq + Hash + ContextItemBytes>(
        store: &S,
        contexts: &ContextStore<Item>,
    ) -> Result<ExecutionState, RuntimeError> {
        let snapshot = store.load_snapshot().map_err(RuntimeError::Store)?;
        let mut state = match ExecutionState::replay_with_contexts(&snapshot.accepted, contexts) {
            Ok(state) => state,
            Err(err) => {
                let mut unchecked =
                    ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
                restore_rejected_ids(&mut unchecked, &snapshot.rejected)?;
                return Err(match err {
                    KernelError::MissingContext(missing) => {
                        RuntimeError::IncompleteContextRecovery(missing)
                    }
                    other => RuntimeError::Kernel(other),
                });
            }
        };
        restore_rejected_ids(&mut state, &snapshot.rejected)?;
        Ok(state)
    }

    pub(super) fn recover<Item: Clone + Eq + Hash + ContextItemBytes>(
        store: S,
        contexts: &ContextStore<Item>,
    ) -> Result<Self, RuntimeError> {
        let state = Self::replay_store(&store, contexts)?;
        Ok(Self { state, store, fresh_store_check: FreshStoreCheck::VerifiedEmptyOrRecovered })
    }

    pub(super) fn apply_and_persist<Item: Clone + Eq + Hash + ContextItemBytes, Diag>(
        &mut self,
        proposal: Proposal<Command, Diag>,
        contexts: &ContextStore<Item>,
    ) -> Result<PersistedOutcome, RuntimeError> {
        self.apply_and_persist_with_origin(proposal, contexts, None, RefusalRoom::Free)
            .map_err(|(err, _)| err)
    }

    pub(super) fn apply_and_persist_with_origin<
        Item: Clone + Eq + Hash + ContextItemBytes,
        Diag,
    >(
        &mut self,
        proposal: Proposal<Command, Diag>,
        contexts: &ContextStore<Item>,
        metadata: Option<&AcceptedReportMetadata>,
        room: RefusalRoom,
    ) -> Result<PersistedOutcome, (RuntimeError, PersistErrorOrigin)> {
        if self.fresh_store_check == FreshStoreCheck::Unchecked {
            let snapshot = self
                .store
                .load_snapshot()
                .map_err(|err| (RuntimeError::Store(err), PersistErrorOrigin::Other))?;
            self.fresh_store_check = if snapshot.is_empty() {
                FreshStoreCheck::VerifiedEmptyOrRecovered
            } else {
                FreshStoreCheck::PreexistingHistoryDetected
            };
        }
        let event_id = proposal.id();
        let store = &mut self.store;
        let mut origin = PersistErrorOrigin::Other;
        self.state
            .apply_with_contexts_and_persist(proposal, contexts, |decision| match decision {
                Ok(accepted) => {
                    origin = match accepted.payload() {
                        Fact::JobSucceeded { .. } => PersistErrorOrigin::AcceptedJobSucceeded,
                        Fact::CompositeEntered { .. } => {
                            PersistErrorOrigin::AcceptedCompositeEntered
                        }
                        _ => PersistErrorOrigin::Other,
                    };
                    match metadata {
                        Some(meta) => store
                            .persist_accepted_with_metadata(accepted, meta)
                            .map_err(RuntimeError::Store),
                        None => store.persist_accepted(accepted).map_err(RuntimeError::Store),
                    }
                }
                Err((rejected_id, refusal)) => {
                    origin = PersistErrorOrigin::Other;
                    let reason = room.describe(refusal);
                    let cursor = metadata.and_then(|meta| meta.job_report_cursor);
                    store.persist_rejected_with_cursor(rejected_id, &reason, cursor).map_err(
                        |err| {
                            origin = refusal_persist_error_origin(&err, refusal);
                            RuntimeError::Store(err)
                        },
                    )
                }
            })
            .map_err(|err| (err, origin))
            .map(|outcome| match outcome {
                Ok(accepted) => PersistedOutcome::Accepted(accepted, Settled(())),
                Err(refusal) => match ReportRefusalReason::try_from_refusal(refusal) {
                    Some(reason) => {
                        PersistedOutcome::Refused { id: event_id, reason, settled: Settled(()) }
                    }
                    None => PersistedOutcome::CapacityExceeded,
                },
            })
    }

    /// Return why `command` would be refused without mutating state or storage.
    pub(super) fn refusal<Item: Clone + Eq + Hash + ContextItemBytes>(
        &self,
        event_id: EventId,
        command: &Command,
        contexts: &ContextStore<Item>,
    ) -> Option<ReportRefusalReason> {
        self.state
            .refusal_with_contexts(event_id, command.clone(), contexts)
            .map(ReportRefusalReason::DomainRejected)
    }

    /// Settle a report that adds no event, by storing that its sequence number is used unless
    /// the store already covers that cursor.
    pub(super) fn settle_without_event<Item>(
        &mut self,
        report: &WorkerReport<Item>,
        seq: Option<JobReportSeq>,
    ) -> Result<Settled, RuntimeError> {
        settle_cursor_without_event(&mut self.store, next_cursor_for(report, seq))
    }
}

fn settle_cursor_without_event(
    store: &mut dyn EventLogStore,
    target: Option<(JobId, JobReportCursor)>,
) -> Result<Settled, RuntimeError> {
    if let Some((job, cursor)) = target
        && store.job_report_cursor(job).is_none_or(|stored| stored.max_cursor(cursor) != stored)
    {
        store.persist_job_report_cursor(job, cursor).map_err(RuntimeError::Store)?;
    }
    Ok(Settled(()))
}
