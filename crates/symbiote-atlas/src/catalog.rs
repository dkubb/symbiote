//! Versioned `PatternCatalog` contract and pure `InMemoryPatternCatalog` store.

use alloc::collections::btree_map::Entry;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::fmt;

use symbiote_petri::GuardTag;

use crate::id::{PatternId, PatternVersion};
use crate::pattern::Pattern;

/// Rejection returned when a `PatternCatalog` operation violates catalog invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// Duplicate `(PatternId, PatternVersion)` key rejected during catalog registration.
    DuplicateVersion {
        /// Conflicting `PatternId`.
        id: PatternId,
        /// Conflicting `PatternVersion`.
        version: PatternVersion,
    },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateVersion { id, version } => write!(
                f,
                "duplicate catalog entry for pattern `{}` version {}",
                id.as_str(),
                version.as_inner()
            ),
        }
    }
}

impl core::error::Error for CatalogError {}

/// Storage contract for named, versioned `Pattern` entries.
pub trait PatternCatalog<A, G = GuardTag> {
    /// Register `pattern`, rejecting duplicate `(PatternId, PatternVersion)` pairs.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::DuplicateVersion`] when `(pattern.id(), pattern.version())`
    /// already exists in this catalog.
    fn register(&mut self, pattern: Pattern<A, G>) -> Result<(), CatalogError>;

    /// Register every `Pattern` in `patterns` in iteration order.
    ///
    /// The default implementation validates every entry against [`Self::get`] and
    /// rejects intra-batch duplicate `(PatternId, PatternVersion)` keys before
    /// invoking [`Self::register`] on each entry. Because `PatternCatalog` does
    /// not require rollback support, a custom implementation whose [`Self::register`]
    /// fails mid-batch may retain earlier entries unless it overrides
    /// `register_batch` with transactional or all-or-nothing semantics (as
    /// [`InMemoryPatternCatalog`] does).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::DuplicateVersion`] when any entry conflicts with
    /// an already-registered `(PatternId, PatternVersion)` or duplicates an
    /// earlier entry in the same batch, or propagates any error returned by
    /// [`Self::register`].
    fn register_batch<I>(&mut self, patterns: I) -> Result<(), CatalogError>
    where
        Self: Sized,
        I: IntoIterator<Item = Pattern<A, G>>,
    {
        let batch: Vec<Pattern<A, G>> = patterns.into_iter().collect();
        let mut seen: BTreeSet<(&PatternId, PatternVersion)> = BTreeSet::new();
        for pattern in &batch {
            let key = (pattern.id(), pattern.version());
            if self.get(key.0, key.1).is_some() || !seen.insert(key) {
                return Err(CatalogError::DuplicateVersion {
                    id: pattern.id().clone(),
                    version: pattern.version(),
                });
            }
        }
        for pattern in batch {
            self.register(pattern)?;
        }
        Ok(())
    }

    /// Look up the exact `(id, version)` `Pattern`, if registered.
    #[must_use]
    fn get(&self, id: &PatternId, version: PatternVersion) -> Option<&Pattern<A, G>>;

    /// Look up the highest-versioned `Pattern` registered under `id`, if any.
    #[must_use]
    fn latest(&self, id: &PatternId) -> Option<&Pattern<A, G>>;

    /// Return all registered `PatternId` values in deterministic sorted order.
    #[must_use]
    fn list_ids(&self) -> Vec<PatternId>;
}

/// Pure, deterministic in-memory `PatternCatalog` backed by ordered maps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InMemoryPatternCatalog<A, G = GuardTag> {
    entries: BTreeMap<PatternId, BTreeMap<PatternVersion, Pattern<A, G>>>,
}

impl<A, G> InMemoryPatternCatalog<A, G> {
    /// Create an empty `InMemoryPatternCatalog`.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { entries: BTreeMap::new() }
    }

    /// Return the total number of registered `(PatternId, PatternVersion)` entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.values().map(BTreeMap::len).sum()
    }

    /// Return `true` when zero `Pattern` entries are registered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl<A, G> Default for InMemoryPatternCatalog<A, G> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<A, G> PatternCatalog<A, G> for InMemoryPatternCatalog<A, G> {
    fn register(&mut self, pattern: Pattern<A, G>) -> Result<(), CatalogError> {
        let id = pattern.id().clone();
        let version = pattern.version();
        let versions = self.entries.entry(id.clone()).or_default();
        match versions.entry(version) {
            Entry::Occupied(_) => Err(CatalogError::DuplicateVersion { id, version }),
            Entry::Vacant(slot) => {
                let _inserted = slot.insert(pattern);
                Ok(())
            }
        }
    }

    fn register_batch<I>(&mut self, patterns: I) -> Result<(), CatalogError>
    where
        Self: Sized,
        I: IntoIterator<Item = Pattern<A, G>>,
    {
        let batch: Vec<Pattern<A, G>> = patterns.into_iter().collect();
        let mut seen: BTreeSet<(&PatternId, PatternVersion)> = BTreeSet::new();
        for pattern in &batch {
            let key = (pattern.id(), pattern.version());
            if self.get(key.0, key.1).is_some() || !seen.insert(key) {
                return Err(CatalogError::DuplicateVersion {
                    id: pattern.id().clone(),
                    version: pattern.version(),
                });
            }
        }
        for pattern in batch {
            let id = pattern.id().clone();
            let version = pattern.version();
            let _inserted = self.entries.entry(id).or_default().insert(version, pattern);
        }
        Ok(())
    }

    fn get(&self, id: &PatternId, version: PatternVersion) -> Option<&Pattern<A, G>> {
        self.entries.get(id).and_then(|versions| versions.get(&version))
    }

    fn latest(&self, id: &PatternId) -> Option<&Pattern<A, G>> {
        self.entries
            .get(id)
            .and_then(|versions| versions.last_key_value().map(|(_, pattern)| pattern))
    }

    fn list_ids(&self) -> Vec<PatternId> {
        self.entries.keys().cloned().collect()
    }
}

#[cfg(test)]
#[path = "../tests/unit/catalog.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/catalog.rs"]
mod proptests;
