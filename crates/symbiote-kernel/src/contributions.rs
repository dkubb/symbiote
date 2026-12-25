//! Which context items each event added, kept so that joins need not compare items again.
//!
//! The kept entries hold only for the store that they were checked against, or for one that
//! extends it. [`CachedContributions`] therefore gives no items. The only way to them,
//! [`CachedContributions::for_store`], compares the stores first.

use std::sync::Arc;

use symbiote_context::{Context, ContextError, ContextId, ContextStore, ContextStoreWitness};
use symbiote_event_log::EventId;

use crate::proofs::dedup_contributions_in_port_order;

/// The items `start..end` of the context `context_id`, added by `event_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Contribution {
    event_id: EventId,
    context_id: ContextId,
    start: usize,
    end: usize,
}

/// Contributions kept in the state, which give no items until compared with a store.
#[derive(Debug, Clone)]
pub(crate) struct CachedContributions {
    witness: ContextStoreWitness,
    entries: Arc<[Contribution]>,
}

impl CachedContributions {
    /// Return the contributions when `store` is, or extends, the store they were made for.
    pub(crate) fn for_store<'a, Item>(
        &self,
        store: &'a ContextStore<Item>,
    ) -> Option<VerifiedContributions<'a, Item>> {
        store
            .is_monotonic_extension_of(&self.witness)
            .then(|| VerifiedContributions { store, entries: Arc::clone(&self.entries) })
    }
}

/// Contributions that hold for the borrowed `store`.
pub(crate) struct VerifiedContributions<'a, Item> {
    store: &'a ContextStore<Item>,
    entries: Arc<[Contribution]>,
}

impl<'a, Item> VerifiedContributions<'a, Item> {
    /// No contributions.
    pub(crate) fn empty(store: &'a ContextStore<Item>) -> Self {
        Self { store, entries: Arc::from([]) }
    }

    /// Open `parts` for `store` and put them together in order, each event once.
    ///
    /// Returns `None` when one of them does not hold for `store`.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when they have too many items.
    pub(crate) fn try_join(
        store: &'a ContextStore<Item>,
        parts: &[&CachedContributions],
    ) -> Result<Option<Self>, ContextError> {
        let parts: Option<Vec<Self>> = parts.iter().map(|part| part.for_store(store)).collect();
        let Some(parts) = parts else {
            return Ok(None);
        };
        let all: Vec<&Contribution> = parts.iter().flat_map(|part| part.entries.iter()).collect();
        let keys_and_lens: Vec<((u16, u64), usize)> = all
            .iter()
            .map(|one| ((*one.event_id.producer(), *one.event_id.seq()), one.end - one.start))
            .collect();
        let Some((kept, _)) = dedup_contributions_in_port_order(&keys_and_lens) else {
            return Err(ContextError::LimitExceeded);
        };
        Ok(Some(Self { store, entries: kept.into_iter().map(|idx| all[idx].clone()).collect() }))
    }

    /// Add what `event_id` added: the items of its context from `start` on, if there are any.
    #[must_use]
    pub(crate) fn with(self, event_id: EventId, context_id: ContextId, start: usize) -> Self {
        let end = self.store.get(context_id).map_or(0, Context::len);
        if start >= end {
            return self;
        }
        let added = Contribution { event_id, context_id, start, end };
        let entries = self.entries.iter().cloned().chain([added]).collect();
        Self { store: self.store, entries }
    }

    /// Return the contributed items in order.
    pub(crate) fn slices(&self) -> Vec<&'a [Item]> {
        self.entries
            .iter()
            .filter_map(|one| {
                let context = self.store.get(one.context_id);
                context.and_then(|context| context.items().get(one.start..one.end))
            })
            .collect()
    }

    /// Keep the contributions for a later call.
    pub(crate) fn cache(&self) -> CachedContributions {
        CachedContributions {
            witness: self.store.provenance_witness(),
            entries: Arc::clone(&self.entries),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/contributions.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/contributions.rs"]
mod proptests;
