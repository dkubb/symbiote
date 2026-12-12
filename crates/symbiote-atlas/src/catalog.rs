//! Versioned `PatternCatalog` contract and pure `InMemoryPatternCatalog` store.

use alloc::collections::BTreeMap;
use alloc::collections::btree_map::Entry;
use alloc::vec::Vec;
use core::fmt;

use symbiote_petri::GuardTag;

use crate::id::{PatternId, PatternVersion};
use crate::pattern::Pattern;

/// Rejection returned when a `PatternCatalog` operation violates catalog invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// A `Pattern` with the same `(PatternId, PatternVersion)` is already registered.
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
                "pattern `{}` version {} is already registered in catalog",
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
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;

    use super::{CatalogError, InMemoryPatternCatalog, PatternCatalog};
    use crate::combinators::sequence;
    use crate::id::{PatternId, PatternVersion};
    use crate::pattern::Pattern;

    fn make_pattern(raw_id: &str, raw_version: u16, action: &str) -> Option<Pattern<String>> {
        let id = PatternId::try_new(raw_id.to_owned()).ok();
        let version = PatternVersion::try_new(raw_version).ok();
        let wf = sequence(vec![action.to_owned()]).ok();
        id.zip(version).zip(wf).map(|((pid, ver), workflow)| Pattern::new(pid, ver, workflow))
    }

    mod catalog_error {
        use super::*;

        #[test]
        fn displays_conflicting_id_and_version() {
            let checked = PatternId::try_new("core/review".to_owned()).map(|id| {
                let err = CatalogError::DuplicateVersion {
                    id,
                    version: PatternVersion::const_new::<2>(),
                };
                let msg = err.to_string();
                assert!(msg.contains("core/review"));
                assert!(msg.contains('2'));
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod in_memory_pattern_catalog {
        use super::*;

        #[test]
        fn starts_empty_and_tracks_entry_count() {
            let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::default();
            assert!(catalog.is_empty());
            assert_eq!(catalog.len(), 0);
            assert_eq!(catalog.list_ids(), Vec::<PatternId>::new());

            let added = make_pattern("core/plan", 1, "plan").map(|pat| {
                assert_eq!(catalog.register(pat), Ok(()));
                assert!(!catalog.is_empty());
                assert_eq!(catalog.len(), 1);
            });
            assert_eq!(added, Some(()));
        }

        mod pattern_catalog {
            use super::*;

            #[test]
            fn registers_versions_resolves_get_latest_and_sorted_ids() {
                let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::new();
                let items = make_pattern("zeta/plan", 1, "z1")
                    .zip(make_pattern("alpha/plan", 3, "a3"))
                    .zip(make_pattern("alpha/plan", 1, "a1"))
                    .zip(make_pattern("alpha/plan", 2, "a2"));

                let checked = items.map(|(((z1, a3), a1), a2)| {
                    let alpha_id = a1.id().clone();
                    let zeta_id = z1.id().clone();

                    assert_eq!(catalog.register(z1.clone()), Ok(()));
                    assert_eq!(catalog.register(a3.clone()), Ok(()));
                    assert_eq!(catalog.register(a1.clone()), Ok(()));
                    assert_eq!(catalog.register(a2.clone()), Ok(()));

                    assert_eq!(catalog.len(), 4);
                    assert_eq!(catalog.get(&alpha_id, PatternVersion::const_new::<1>()), Some(&a1));
                    assert_eq!(catalog.get(&alpha_id, PatternVersion::const_new::<2>()), Some(&a2));
                    assert_eq!(catalog.get(&alpha_id, PatternVersion::const_new::<3>()), Some(&a3));
                    assert_eq!(catalog.get(&alpha_id, PatternVersion::const_new::<4>()), None);
                    assert_eq!(catalog.latest(&alpha_id), Some(&a3));
                    assert_eq!(catalog.latest(&zeta_id), Some(&z1));
                    assert_eq!(catalog.list_ids(), vec![alpha_id, zeta_id]);

                    let missing = PatternId::try_new("missing/id".to_owned()).map(|missing_id| {
                        assert_eq!(
                            catalog.get(&missing_id, PatternVersion::const_new::<1>()),
                            None
                        );
                        assert_eq!(catalog.latest(&missing_id), None);
                    });
                    assert_eq!(missing, Ok(()));
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_duplicate_id_and_version_without_overwriting() {
                let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::new();
                let pair = make_pattern("core/check", 1, "first").zip(make_pattern(
                    "core/check",
                    1,
                    "second",
                ));

                let checked = pair.map(|(first, second)| {
                    let id = first.id().clone();
                    let version = first.version();
                    assert_eq!(catalog.register(first.clone()), Ok(()));
                    assert_eq!(
                        catalog.register(second),
                        Err(CatalogError::DuplicateVersion { id: id.clone(), version })
                    );
                    assert_eq!(catalog.get(&id, version), Some(&first));
                    assert_eq!(catalog.len(), 1);
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;
    use alloc::collections::BTreeMap;
    use alloc::collections::btree_map::Entry;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use proptest::prelude::*;

    use super::{CatalogError, InMemoryPatternCatalog, PatternCatalog};
    use crate::combinators::sequence;
    use crate::id::{PatternId, PatternVersion};
    use crate::pattern::Pattern;

    mod in_memory_pattern_catalog {
        use super::*;

        mod pattern_catalog {
            use super::*;

            proptest! {
                #[test]
                fn matches_reference_model_for_register_get_latest_and_list_ids(
                    ops in prop::collection::vec(
                        (prop::sample::select(vec!["alpha", "beta", "gamma"]), 1u16..=6u16),
                        1..=24
                    )
                ) {
                    let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::new();
                    let mut expected: BTreeMap<PatternId, BTreeMap<PatternVersion, Pattern<String>>> =
                        BTreeMap::new();

                    for (idx, (raw_id, raw_ver)) in ops.into_iter().enumerate() {
                        let built = PatternId::try_new(raw_id.to_owned())
                            .ok()
                            .zip(PatternVersion::try_new(raw_ver).ok())
                            .zip(sequence(vec![alloc::format!("action_{idx}")]).ok());
                        let step_ok = built.map(|((id, version), wf)| {
                            let pat = Pattern::new(id.clone(), version, wf);
                            let entry = expected.entry(id.clone()).or_default();
                            match entry.entry(version) {
                                Entry::Occupied(_) => {
                                    catalog.register(pat)
                                        == Err(CatalogError::DuplicateVersion { id, version })
                                }
                                Entry::Vacant(slot) => {
                                    let inserted = catalog.register(pat.clone()).is_ok();
                                    let _stored = slot.insert(pat);
                                    inserted
                                }
                            }
                        });
                        prop_assert_eq!(step_ok, Some(true));
                    }

                    let expected_ids: Vec<PatternId> = expected.keys().cloned().collect();
                    prop_assert_eq!(catalog.list_ids(), expected_ids);
                    let expected_total: usize = expected.values().map(BTreeMap::len).sum();
                    prop_assert_eq!(catalog.len(), expected_total);

                    for (id, versions) in &expected {
                        for (&ver, pat) in versions {
                            prop_assert_eq!(catalog.get(id, ver), Some(pat));
                        }
                        let max_pat = versions.last_key_value().map(|(_, p)| p);
                        prop_assert_eq!(catalog.latest(id), max_pat);
                    }
                }
            }
        }
    }
}
