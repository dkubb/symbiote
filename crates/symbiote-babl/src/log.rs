//! Pure Sans-I/O causal [`SignalLog`] built over `symbiote_event_log::EventLog`.

use symbiote_event_log::{
    Accepted, CausalDepth, EventCapacity, EventId, EventLog, Proposal, Refusal,
};
use thiserror::Error;

use crate::domain::{ClaimStatus, CrateName, RequirementTag};
use crate::event::{PreferenceTension, SignalBody, SignalEvent, TradeOffCaseStudy};
use crate::proofs::check_claim_transition;

/// Domain-level admission rejection returned by [`SignalLog::admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SignalAdmissionError {
    /// A ruling attempted an illegal [`ClaimStatus`] transition from its target event.
    #[error("illegal claim lifecycle transition on `{target}`: `{from}` -> `{to}`")]
    InvalidLifecycleTransition {
        /// Target parent `EventId` being transitioned.
        target: EventId,
        /// Effective [`ClaimStatus`] of `target` immediately before this ruling.
        from: ClaimStatus,
        /// Disallowed target [`ClaimStatus`].
        to: ClaimStatus,
    },
}

fn effective_status_in_event_log(log: &EventLog<SignalEvent>, id: EventId) -> Option<ClaimStatus> {
    let mut current = log.get(id)?.payload().status();
    for accepted in log.accepted() {
        if let SignalBody::HumanRuling(ruling) = accepted.payload().body()
            && ruling.target_event == id
        {
            current = accepted.payload().status();
        }
    }
    Some(current)
}

/// Pure Sans-I/O append-only causal signal log enforcing causal closure and lifecycle laws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalLog {
    inner: EventLog<SignalEvent>,
}

impl SignalLog {
    /// Construct an empty [`SignalLog`] with explicit accepted and rejected capacities.
    #[must_use]
    pub fn new(max_events: EventCapacity, max_rejected: EventCapacity) -> Self {
        Self { inner: EventLog::with_limits(max_events, max_rejected) }
    }

    /// Construct an empty [`SignalLog`] using `EventLog`'s default bounded capacities.
    #[must_use]
    pub fn with_defaults() -> Self {
        Self { inner: EventLog::default() }
    }

    /// Admit a fresh `(EventId, SignalEvent)` into the causal log, enforcing both
    /// `EventLog` causal invariants and `ClaimStatus` lifecycle transition laws.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal`] when causal closure, monotonic sequencing, capacity limits,
    /// or [`SignalAdmissionError::InvalidLifecycleTransition`] rejects admission.
    pub fn admit(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, Refusal<SignalAdmissionError>> {
        self.inner.admit(Proposal::new(id, event), |log, candidate| {
            if let SignalBody::HumanRuling(ruling) = candidate.body() {
                return effective_status_in_event_log(log, ruling.target_event).map_or(
                    Ok(()),
                    |prior| {
                        let next = candidate.status();
                        if check_claim_transition(prior, next) {
                            Ok(())
                        } else {
                            Err(SignalAdmissionError::InvalidLifecycleTransition {
                                target: ruling.target_event,
                                from: prior,
                                to: next,
                            })
                        }
                    },
                );
            }
            Ok(())
        })
    }

    /// Compute the replay-projected [`ClaimStatus`] of `id` after applying all
    /// admitted `HumanRuling` events targeting `id` in admission order.
    #[must_use]
    pub fn effective_status(&self, id: EventId) -> Option<ClaimStatus> {
        effective_status_in_event_log(&self.inner, id)
    }

    /// Return the number of admitted signals.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.accepted().len()
    }

    /// Return `true` iff zero signals have been admitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.accepted().is_empty()
    }

    /// Borrow all admitted [`Accepted<SignalEvent>`] values in admission order.
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<SignalEvent>] {
        self.inner.accepted()
    }

    /// Look up one admitted signal by [`EventId`].
    #[must_use]
    pub fn get(&self, id: EventId) -> Option<&Accepted<SignalEvent>> {
        self.inner.get(id)
    }

    /// Return the view-independent [`CausalDepth`] of an admitted signal.
    #[must_use]
    pub fn causal_depth(&self, id: EventId) -> Option<CausalDepth> {
        self.inner.causal_depth(id)
    }

    /// Iterate over admitted signals whose `affected_crates` includes `crate_name`.
    pub fn events_for_crate<'a>(
        &'a self,
        crate_name: &'a CrateName,
    ) -> impl Iterator<Item = &'a Accepted<SignalEvent>> + 'a {
        self.inner
            .accepted()
            .iter()
            .filter(move |acc| acc.payload().affected_crates().contains(crate_name))
    }

    /// Iterate over admitted signals whose `linked_tags` includes `tag`.
    pub fn events_for_tag<'a>(
        &'a self,
        tag: &'a RequirementTag,
    ) -> impl Iterator<Item = &'a Accepted<SignalEvent>> + 'a {
        self.inner.accepted().iter().filter(move |acc| acc.payload().linked_tags().contains(tag))
    }

    /// Iterate over all admitted `Contested` [`PreferenceTension`] payloads paired with their `EventId`.
    pub fn contested_tensions(&self) -> impl Iterator<Item = (EventId, &PreferenceTension)> {
        self.inner.accepted().iter().filter_map(|acc| match acc.payload().body() {
            SignalBody::PreferenceTension(tension) => Some((acc.id(), tension)),
            SignalBody::Observation(_) | SignalBody::Proposal(_) | SignalBody::HumanRuling(_) => {
                None
            }
        })
    }

    /// Iterate over admitted [`PreferenceTension`] payloads whose replay-projected
    /// [`Self::effective_status`] is still [`ClaimStatus::Contested`].
    pub fn active_contested_tensions(&self) -> impl Iterator<Item = (EventId, &PreferenceTension)> {
        self.contested_tensions()
            .filter(|&(id, _)| self.effective_status(id) == Some(ClaimStatus::Contested))
    }

    /// Iterate over all admitted [`TradeOffCaseStudy`] values attached to human rulings.
    pub fn trade_off_case_studies(&self) -> impl Iterator<Item = (EventId, &TradeOffCaseStudy)> {
        self.inner.accepted().iter().filter_map(|acc| match acc.payload().body() {
            SignalBody::HumanRuling(ruling) => {
                ruling.trade_off.as_ref().map(|study| (acc.id(), study))
            }
            SignalBody::Observation(_)
            | SignalBody::Proposal(_)
            | SignalBody::PreferenceTension(_) => None,
        })
    }
}

impl Default for SignalLog {
    fn default() -> Self {
        Self::with_defaults()
    }
}

#[cfg(test)]
#[path = "../tests/unit/log.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/log.rs"]
mod proptests;
