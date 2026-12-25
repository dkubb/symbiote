//! In-memory mirror shared by every event log store and by log replay.

use symbiote_event_log::{Accepted, CausalDepth, EventCapacity, EventId, EventLog, Proposal};
use symbiote_kernel::Fact;

#[cfg(feature = "serde")]
use crate::domain::{CorruptLogReason, PersistedArtifactKind};
use crate::domain::{StoreCapacityResource, StoreCausalRefusalKind};
use crate::event_store::{EventLogSnapshot, StoreCausalViolation, StoreError, causal_refusal_kind};
use crate::rejected_reasons::{FreshPlace, NoFreshPlace, ReasonSlot, RejectedReasons};

/// Error classification context for [`EventLedger::admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmitMode {
    /// Live admission into an in-memory or durable store.
    Live,
    /// Replay of an on-disk event log line.
    #[cfg(feature = "serde")]
    Replay { line: usize },
}

/// Causal log together with the refusal reason of every rejected [`EventId`].
///
/// [`RejectedReasons`] is the only record of the rejected events. The set of rejected
/// identifiers that an [`EventLog`] can keep stays empty here: [`Self::admit`] refuses
/// a rejected identifier itself and never lets the log record a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventLedger {
    log: EventLog<Fact>,
    rejected: RejectedReasons,
}

/// State of one [`EventId`] in an [`EventLedger`] when a refusal is recorded.
#[derive(Debug)]
pub(crate) enum RejectedEntry<'a> {
    /// The identifier belongs to an accepted event.
    AlreadyAccepted,
    /// The identifier was rejected earlier.
    AlreadyRejected,
    /// The identifier is new and the count cap leaves room for it.
    Fresh(FreshRejection<'a>),
}

/// New identifier with a reserved place under the count cap.
#[derive(Debug)]
pub(crate) struct FreshRejection<'a>(FreshPlace<'a>);

impl EventLedger {
    /// Create an empty ledger with the given rejected-event and reason-byte caps.
    pub(crate) const fn with_limits(max_rejected: EventCapacity, max_reason_bytes: usize) -> Self {
        Self {
            log: EventLog::new(),
            rejected: RejectedReasons::with_limits(max_rejected, max_reason_bytes),
        }
    }

    /// Accepted facts in append order.
    pub(crate) fn accepted(&self) -> &[Accepted<Fact>] {
        self.log.accepted()
    }

    /// Rejected identifiers and their reasons in append order.
    pub(crate) fn rejected_reasons(&self) -> &[(EventId, String)] {
        self.rejected.entries()
    }

    /// Return `true` when nothing was accepted or rejected.
    pub(crate) const fn is_empty(&self) -> bool {
        self.log.is_empty() && self.rejected.entries().is_empty()
    }

    /// Return `true` when `id` was accepted or rejected earlier.
    pub(crate) fn contains(&self, id: EventId) -> bool {
        self.log.contains_accepted(id) || self.rejected.contains(id)
    }

    /// Copy the accepted facts and rejected identifiers.
    pub(crate) fn snapshot(&self) -> EventLogSnapshot {
        EventLogSnapshot {
            accepted: self.log.accepted().to_vec(),
            rejected: self.rejected.entries().iter().map(|(id, _)| *id).collect(),
        }
    }

    /// Check `payload` against the causal history, call `persist`, then append the fact.
    ///
    /// A refusal, a depth mismatch or a `persist` error leaves the ledger unchanged.
    pub(crate) fn admit(
        &mut self,
        id: EventId,
        payload: Fact,
        expected_depth: CausalDepth,
        mode: AdmitMode,
        persist: &mut dyn FnMut() -> Result<(), StoreError>,
    ) -> Result<Accepted<Fact>, StoreError> {
        let invalid = |kind: StoreCausalRefusalKind| match mode {
            AdmitMode::Live => {
                StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent { id, kind })
            }
            #[cfg(feature = "serde")]
            AdmitMode::Replay { line } => StoreError::CorruptLog {
                artifact: PersistedArtifactKind::EventLog,
                reason: CorruptLogReason::InvalidCausalEvent,
                line: Some(line),
            },
        };
        if self.rejected.contains(id) {
            return Err(invalid(StoreCausalRefusalKind::RepeatedRejectedId));
        }
        self.log
            .admit_with_persist(
                Proposal::new(id, payload),
                |_, _| Ok::<(), core::convert::Infallible>(()),
                |decision| match decision {
                    Ok(validated) if validated.depth() != expected_depth => Err(match mode {
                        AdmitMode::Live => {
                            StoreError::CausalViolation(StoreCausalViolation::CausalDepthMismatch {
                                id,
                                expected: validated.depth(),
                                actual: expected_depth,
                            })
                        }
                        #[cfg(feature = "serde")]
                        AdmitMode::Replay { line } => StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::CausalDepthMismatch,
                            line: Some(line),
                        },
                    }),
                    Ok(_) => persist(),
                    Err((_, refusal)) => Err(invalid(causal_refusal_kind(refusal))),
                },
            )?
            .map_err(|refusal| invalid(causal_refusal_kind(&refusal)))
    }

    /// Classify `id` and reserve its place when it is new.
    pub(crate) fn rejected_entry(&mut self, id: EventId) -> Result<RejectedEntry<'_>, StoreError> {
        if self.log.contains_accepted(id) {
            return Ok(RejectedEntry::AlreadyAccepted);
        }
        let max_rejected = self.rejected.max_entries();
        match self.rejected.fresh(id) {
            Ok(place) => Ok(RejectedEntry::Fresh(FreshRejection(place))),
            Err(NoFreshPlace::Listed) => Ok(RejectedEntry::AlreadyRejected),
            Err(NoFreshPlace::Full) => Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedEvents,
                limit: max_rejected.as_usize(),
            }),
        }
    }
}

impl<'a> FreshRejection<'a> {
    /// Reserve `reason` under the cumulative byte cap.
    ///
    /// The slot waits for durable persistence. Dropping it leaves the ledger unchanged.
    pub(crate) fn reserve(self, reason: String) -> Result<ReasonSlot<'a>, StoreError> {
        self.0.reserve(reason).map_err(|limit| StoreError::CapacityExceeded {
            resource: StoreCapacityResource::RejectedReasonBytes,
            limit,
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/event_ledger.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/event_ledger.rs"]
mod proptests;
