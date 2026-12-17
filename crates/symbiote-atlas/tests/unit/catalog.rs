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
    let version = PatternVersion::try_from_u16(raw_version);
    let wf = sequence(vec![action.to_owned()]).ok();
    id.zip(version).zip(wf).map(|((pid, ver), workflow)| Pattern::new(pid, ver, workflow))
}

mod catalog_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn displays_conflicting_id_and_version_without_claiming_prior_registration() {
                    let checked = PatternId::try_new("core/review".to_owned()).map(|id| {
                        let err = CatalogError::DuplicateVersion {
                            id,
                            version: PatternVersion::const_new::<2>(),
                        };
                        let msg = err.to_string();
                        assert_eq!(
                            msg,
                            "duplicate catalog entry for pattern `core/review` version 2"
                        );
                        assert!(!msg.contains("already registered"));
                    });
                    assert_eq!(checked, Ok(()));
                }
            }
        }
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
                    assert_eq!(catalog.get(&missing_id, PatternVersion::const_new::<1>()), None);
                    assert_eq!(catalog.latest(&missing_id), None);
                });
                assert_eq!(missing, Ok(()));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_duplicate_id_and_version_without_overwriting() {
            let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::new();
            let pair =
                make_pattern("core/check", 1, "first").zip(make_pattern("core/check", 1, "second"));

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

        mod register_batch {
            use super::*;

            mod a {
                use super::*;

                mod g {
                    use super::*;

                    #[test]
                    fn inserts_all_entries_atomically_and_rejects_existing_or_intra_batch_duplicates()
                     {
                        let items = make_pattern("core/alpha", 1, "a1")
                            .zip(make_pattern("core/beta", 1, "b1"))
                            .zip(make_pattern("core/beta", 1, "b1-dup"))
                            .zip(make_pattern("core/gamma", 1, "g1"));
                        let checked = items.map(|(((alpha, beta), beta_dup), gamma)| {
                            let mut catalog: InMemoryPatternCatalog<String> =
                                InMemoryPatternCatalog::new();
                            // Intra-batch duplicate leaves catalog empty.
                            assert_eq!(
                                catalog
                                    .register_batch(vec![alpha.clone(), beta.clone(), beta_dup,]),
                                Err(CatalogError::DuplicateVersion {
                                    id: beta.id().clone(),
                                    version: beta.version(),
                                })
                            );
                            assert!(catalog.is_empty());

                            // Valid batch inserts all entries.
                            assert_eq!(
                                catalog.register_batch(vec![alpha.clone(), beta.clone()]),
                                Ok(())
                            );
                            assert_eq!(catalog.len(), 2);

                            // Pre-existing conflict leaves existing catalog untouched (gamma not inserted).
                            assert_eq!(
                                catalog.register_batch(vec![gamma.clone(), beta.clone()]),
                                Err(CatalogError::DuplicateVersion {
                                    id: beta.id().clone(),
                                    version: beta.version(),
                                })
                            );
                            assert_eq!(catalog.len(), 2);
                            assert_eq!(catalog.get(gamma.id(), gamma.version()), None);
                        });
                        assert_eq!(checked, Some(()));
                    }
                }
            }
        }
    }
}

mod pattern_catalog {
    use super::*;

    struct DefaultBatchCatalog {
        inner: InMemoryPatternCatalog<String>,
        fail_on_call: Option<usize>,
        calls: usize,
    }

    impl DefaultBatchCatalog {
        const fn new(fail_on_call: Option<usize>) -> Self {
            Self { inner: InMemoryPatternCatalog::new(), fail_on_call, calls: 0 }
        }
    }

    impl PatternCatalog<String> for DefaultBatchCatalog {
        fn register(&mut self, pattern: Pattern<String>) -> Result<(), CatalogError> {
            let idx = self.calls;
            self.calls += 1;
            if self.fail_on_call == Some(idx) {
                return Err(CatalogError::DuplicateVersion {
                    id: pattern.id().clone(),
                    version: pattern.version(),
                });
            }
            self.inner.register(pattern)
        }

        fn get(&self, id: &PatternId, version: PatternVersion) -> Option<&Pattern<String>> {
            self.inner.get(id, version)
        }

        fn latest(&self, id: &PatternId) -> Option<&Pattern<String>> {
            self.inner.latest(id)
        }

        fn list_ids(&self) -> Vec<PatternId> {
            self.inner.list_ids()
        }
    }

    mod register_batch {
        use super::*;

        #[test]
        fn preflights_duplicates_and_propagates_mid_batch_register_errors() {
            let items = make_pattern("core/alpha", 1, "a1")
                .zip(make_pattern("core/beta", 1, "b1"))
                .zip(make_pattern("core/beta", 1, "b1-dup"))
                .zip(make_pattern("core/gamma", 1, "g1"));
            let checked = items.map(|(((alpha, beta), beta_dup), gamma)| {
                let mut catalog = DefaultBatchCatalog::new(None);
                assert_eq!(
                    catalog.register_batch(vec![alpha.clone(), beta.clone(), beta_dup]),
                    Err(CatalogError::DuplicateVersion {
                        id: beta.id().clone(),
                        version: beta.version(),
                    })
                );
                assert_eq!(catalog.calls, 0);
                assert!(catalog.inner.is_empty());

                assert_eq!(catalog.register_batch(vec![alpha.clone(), beta.clone()]), Ok(()));
                assert_eq!(catalog.calls, 2);
                assert_eq!(catalog.latest(alpha.id()), Some(&alpha));
                assert_eq!(catalog.list_ids(), vec![alpha.id().clone(), beta.id().clone()]);

                assert_eq!(
                    catalog.register_batch(vec![gamma.clone(), beta.clone()]),
                    Err(CatalogError::DuplicateVersion {
                        id: beta.id().clone(),
                        version: beta.version(),
                    })
                );
                assert_eq!(catalog.calls, 2);
                assert_eq!(catalog.get(gamma.id(), gamma.version()), None);

                // Mid-batch register error propagates and leaves the prefix inserted.
                let mut failing = DefaultBatchCatalog::new(Some(1));
                assert_eq!(
                    failing.register_batch(vec![alpha.clone(), beta.clone(), gamma]),
                    Err(CatalogError::DuplicateVersion {
                        id: beta.id().clone(),
                        version: beta.version(),
                    })
                );
                assert_eq!(failing.inner.len(), 1);
                assert_eq!(failing.get(alpha.id(), alpha.version()), Some(&alpha));
            });
            assert_eq!(checked, Some(()));
        }
    }
}
