use alloc::vec::Vec;

use symbiote_petri::GuardTag;

use crate::action::WorkflowAction;
use crate::catalog::{CatalogError, InMemoryPatternCatalog, PatternCatalog};
use crate::id::{PatternId, PatternVersion};
use crate::pattern::Pattern;

pub(super) struct BatchOnlyCatalog {
    pub(super) inner: InMemoryPatternCatalog<WorkflowAction, GuardTag>,
    pub(super) batches: Vec<Vec<PatternId>>,
    pub(super) direct_register_calls: usize,
}

impl BatchOnlyCatalog {
    pub(super) const fn new() -> Self {
        Self { inner: InMemoryPatternCatalog::new(), batches: Vec::new(), direct_register_calls: 0 }
    }
}

impl PatternCatalog<WorkflowAction, GuardTag> for BatchOnlyCatalog {
    fn register(&mut self, pattern: Pattern<WorkflowAction, GuardTag>) -> Result<(), CatalogError> {
        self.direct_register_calls += 1;
        Err(CatalogError::DuplicateVersion { id: pattern.id().clone(), version: pattern.version() })
    }

    fn register_batch<I>(&mut self, patterns: I) -> Result<(), CatalogError>
    where
        Self: Sized,
        I: IntoIterator<Item = Pattern<WorkflowAction, GuardTag>>,
    {
        let batch: Vec<Pattern<WorkflowAction, GuardTag>> = patterns.into_iter().collect();
        self.batches.push(batch.iter().map(|pat| pat.id().clone()).collect());
        self.inner.register_batch(batch)
    }

    fn get(
        &self,
        id: &PatternId,
        version: PatternVersion,
    ) -> Option<&Pattern<WorkflowAction, GuardTag>> {
        self.inner.get(id, version)
    }

    fn latest(&self, id: &PatternId) -> Option<&Pattern<WorkflowAction, GuardTag>> {
        self.inner.latest(id)
    }

    fn list_ids(&self) -> Vec<PatternId> {
        self.inner.list_ids()
    }
}
