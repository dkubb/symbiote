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

mod catalog_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use alloc::string::ToString;

                use super::*;

                proptest! {
                    #[test]
                    fn formats_conflicting_id_and_version_without_claiming_prior_registration(
                        raw_id in "[a-z0-9/_-]{1,64}",
                        raw_ver in 1u16..=u16::MAX,
                    ) {
                        let built = PatternId::try_new(raw_id)
                            .ok()
                            .zip(PatternVersion::try_from_u16(raw_ver));
                        prop_assert!(built.is_some());
                        if let Some((id, version)) = built {
                            let expected = alloc::format!(
                                "duplicate catalog entry for pattern `{}` version {}",
                                id.as_str(),
                                version.as_inner()
                            );
                            let msg = CatalogError::DuplicateVersion { id, version }.to_string();
                            prop_assert_eq!(&msg, &expected);
                            prop_assert!(!msg.contains("already registered"));
                        }
                    }
                }
            }
        }
    }
}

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
                let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::default();
                prop_assert_eq!(&catalog, &InMemoryPatternCatalog::<String>::new());
                prop_assert!(catalog.is_empty());
                let mut expected: BTreeMap<PatternId, BTreeMap<PatternVersion, Pattern<String>>> =
                    BTreeMap::new();

                for (idx, (raw_id, raw_ver)) in ops.into_iter().enumerate() {
                    let built = PatternId::try_new(raw_id.to_owned())
                        .ok()
                        .zip(PatternVersion::try_from_u16(raw_ver))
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

        mod register_batch {
            use super::*;

            mod a {
                use super::*;

                mod g {
                    use super::*;

                    proptest! {
                            #[test]
                            fn is_all_or_nothing_against_reference_model(
                                seed in prop::collection::vec(
                                    (prop::sample::select(vec!["alpha", "beta", "gamma"]), 1u16..=4u16),
                                    0..=6
                                ),
                                batch_specs in prop::collection::vec(
                                    (prop::sample::select(vec!["alpha", "beta", "gamma", "delta"]), 1u16..=4u16),
                                    0..=8
                                ),
                            ) {
                                let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::default();
                    prop_assert_eq!(&catalog, &InMemoryPatternCatalog::<String>::new());
                    prop_assert!(catalog.is_empty());
                                for (idx, (raw_id, raw_ver)) in seed.into_iter().enumerate() {
                                    let built = PatternId::try_new(raw_id.to_owned())
                                        .ok()
                                        .zip(PatternVersion::try_from_u16(raw_ver))
                                        .zip(sequence(vec![alloc::format!("seed_{idx}")]).ok());
                                    prop_assert!(built.is_some());
                                    if let Some(((id, version), wf)) = built {
                                        drop(catalog.register(Pattern::new(id, version, wf)));
                                    }
                                }
                                let snapshot = catalog.clone();

                                let batch: Option<Vec<Pattern<String>>> = batch_specs
                                    .into_iter()
                                    .enumerate()
                                    .map(|(idx, (raw_id, raw_ver))| {
                                        PatternId::try_new(raw_id.to_owned())
                                            .ok()
                                            .zip(PatternVersion::try_from_u16(raw_ver))
                                            .zip(sequence(vec![alloc::format!("batch_{idx}")]).ok())
                                            .map(|((id, version), wf)| Pattern::new(id, version, wf))
                                    })
                                    .collect();
                                prop_assert!(batch.is_some());
                                if let Some(batch) = batch {
                                    let mut seen = alloc::collections::BTreeSet::new();
                                    let expected_conflict = batch.iter().find_map(|pat| {
                                        let key = (pat.id().clone(), pat.version());
                                        if snapshot.get(&key.0, key.1).is_some() || !seen.insert(key.clone()) {
                                            Some(CatalogError::DuplicateVersion { id: key.0, version: key.1 })
                                        } else {
                                            None
                                        }
                                    });
                                    let result = catalog.register_batch(batch.clone());
                                    if let Some(err) = expected_conflict {
                                        prop_assert_eq!(result, Err(err));
                                        prop_assert_eq!(catalog, snapshot);
                                    } else {
                                        prop_assert_eq!(result, Ok(()));
                                        prop_assert_eq!(catalog.len(), snapshot.len() + batch.len());
                                        for pat in &batch {
                                            prop_assert_eq!(catalog.get(pat.id(), pat.version()), Some(pat));
                                        }
                                    }
                                }
                            }
                        }
                }
            }
        }
    }
}

mod pattern_catalog {
    use super::*;

    struct PropDefaultBatchCatalog {
        inner: InMemoryPatternCatalog<String>,
        fail_on_call: Option<usize>,
        calls: usize,
    }

    impl PropDefaultBatchCatalog {
        const fn new(fail_on_call: Option<usize>) -> Self {
            Self { inner: InMemoryPatternCatalog::new(), fail_on_call, calls: 0 }
        }
    }

    impl PatternCatalog<String> for PropDefaultBatchCatalog {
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

        proptest! {
            #[test]
            fn preflights_conflicts_and_leaves_prefix_on_mid_batch_register_error(
                count in 1usize..=6usize,
                fail_raw in 0usize..6usize,
            ) {
                let fail_idx = fail_raw % count;
                let batch: Option<Vec<Pattern<String>>> = (0..count)
                    .map(|idx| {
                        PatternId::try_new(alloc::format!("core/item-{idx}"))
                            .ok()
                            .zip(sequence(vec![alloc::format!("act-{idx}")]).ok())
                            .map(|(id, wf)| {
                                Pattern::new(id, PatternVersion::const_new::<1>(), wf)
                            })
                    })
                    .collect();
                prop_assert!(batch.is_some());
                if let Some(batch) = batch {
                    let mut ok_cat = PropDefaultBatchCatalog::new(None);
                    prop_assert_eq!(ok_cat.register_batch(batch.clone()), Ok(()));
                    prop_assert_eq!(ok_cat.inner.len(), count);
                    prop_assert_eq!(ok_cat.list_ids().len(), count);
                    prop_assert_eq!(ok_cat.latest(batch[0].id()), Some(&batch[0]));

                    let mut dup_cat = PropDefaultBatchCatalog::new(None);
                    prop_assert_eq!(dup_cat.inner.register(batch[fail_idx].clone()), Ok(()));
                    prop_assert_eq!(
                        dup_cat.register_batch(batch.clone()),
                        Err(CatalogError::DuplicateVersion {
                            id: batch[fail_idx].id().clone(),
                            version: batch[fail_idx].version(),
                        })
                    );
                    prop_assert_eq!(dup_cat.calls, 0);
                    prop_assert_eq!(dup_cat.inner.len(), 1);

                    let mut mid_fail = PropDefaultBatchCatalog::new(Some(fail_idx));
                    prop_assert_eq!(
                        mid_fail.register_batch(batch.clone()),
                        Err(CatalogError::DuplicateVersion {
                            id: batch[fail_idx].id().clone(),
                            version: batch[fail_idx].version(),
                        })
                    );
                    prop_assert_eq!(mid_fail.inner.len(), fail_idx);
                }
            }

            #[test]
            fn rejects_intra_batch_duplicates_against_empty_catalog_without_register_calls(
                versions in prop::collection::vec(1u16..=u16::MAX, 1..=6),
                dup_raw in 0usize..6usize,
                offset_raw in 0usize..6usize,
                alt_step in 1u16..u16::MAX,
            ) {
                let count = versions.len();
                let dup_idx = dup_raw % count;
                let insert_pos = (dup_idx + 1) + (offset_raw % (count - dup_idx));
                let dup_raw_ver = versions[dup_idx];
                let span = u16::MAX - dup_raw_ver;
                let alt_raw_ver = if alt_step <= span {
                    dup_raw_ver + alt_step
                } else {
                    alt_step - span
                };
                let batch: Option<Vec<Pattern<String>>> = versions
                    .iter()
                    .enumerate()
                    .map(|(idx, &raw_ver)| {
                        PatternId::try_new(alloc::format!("core/item-{idx}"))
                            .ok()
                            .zip(PatternVersion::try_from_u16(raw_ver))
                            .zip(sequence(vec![alloc::format!("act-{idx}")]).ok())
                            .map(|((id, version), wf)| Pattern::new(id, version, wf))
                    })
                    .collect();
                let extras = PatternVersion::try_from_u16(alt_raw_ver)
                    .zip(sequence(vec!["act-alt".to_owned()]).ok())
                    .zip(sequence(vec!["act-dup".to_owned()]).ok());
                prop_assert!(batch.is_some());
                prop_assert!(extras.is_some());
                if let (Some(mut batch), Some(((alt_ver, alt_wf), dup_wf))) = (batch, extras) {
                    let duplicated = batch[dup_idx].clone();
                    let sibling = Pattern::new(duplicated.id().clone(), alt_ver, alt_wf);

                    // Positive control: same PatternId with a different PatternVersion
                    // succeeds both intra-batch and against a pre-seeded catalog.
                    let mut distinct_ver_batch = batch.clone();
                    distinct_ver_batch.insert(insert_pos, sibling.clone());
                    let mut distinct_cat = PropDefaultBatchCatalog::new(None);
                    prop_assert_eq!(distinct_cat.register_batch(distinct_ver_batch), Ok(()));
                    prop_assert_eq!(distinct_cat.calls, count + 1);
                    prop_assert_eq!(distinct_cat.inner.len(), count + 1);
                    prop_assert_eq!(
                        distinct_cat.get(duplicated.id(), duplicated.version()),
                        Some(&duplicated)
                    );
                    prop_assert_eq!(distinct_cat.get(duplicated.id(), alt_ver), Some(&sibling));

                    let mut seeded_other_ver = PropDefaultBatchCatalog::new(None);
                    prop_assert_eq!(seeded_other_ver.inner.register(sibling.clone()), Ok(()));
                    prop_assert_eq!(seeded_other_ver.register_batch(batch.clone()), Ok(()));
                    prop_assert_eq!(seeded_other_ver.calls, count);
                    prop_assert_eq!(seeded_other_ver.inner.len(), count + 1);
                    prop_assert_eq!(
                        seeded_other_ver.get(duplicated.id(), duplicated.version()),
                        Some(&duplicated)
                    );
                    prop_assert_eq!(
                        seeded_other_ver.get(duplicated.id(), alt_ver),
                        Some(&sibling)
                    );

                    // Negative case: same PatternId and same PatternVersion is rejected
                    // before any register() call.
                    let repeated = Pattern::new(
                        duplicated.id().clone(),
                        duplicated.version(),
                        dup_wf,
                    );
                    batch.insert(insert_pos, repeated);

                    let mut empty_cat = PropDefaultBatchCatalog::new(None);
                    prop_assert_eq!(
                        empty_cat.register_batch(batch),
                        Err(CatalogError::DuplicateVersion {
                            id: duplicated.id().clone(),
                            version: duplicated.version(),
                        })
                    );
                    prop_assert_eq!(empty_cat.calls, 0);
                    prop_assert!(empty_cat.inner.is_empty());
                }
            }
        }
    }
}
