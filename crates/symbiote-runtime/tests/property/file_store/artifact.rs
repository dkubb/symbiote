use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_kernel::ArtifactDigest;

use super::FileArtifactStore;
use crate::artifact_store::{ArtifactLookup, ArtifactStore};
use crate::domain::ArtifactStatus;

static NEXT_PROP_ID: AtomicU64 = AtomicU64::new(1);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new() -> Self {
        let seq = NEXT_PROP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-artifact-prop-{}-{seq}", std::process::id()));
        drop(fs::remove_dir_all(&path));
        Self { path }
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

mod file_artifact_store {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn put_then_get_and_readonly_get_round_trip_any_bounded_payload(
            payload in prop::collection::vec(any::<u8>(), 0..=256),
            tamper_byte in any::<u8>(),
        ) {
            let dir = PropTempDir::new();
            let opened = FileArtifactStore::open(&dir.path);
            prop_assert!(opened.is_ok());
            if let Ok(mut store) = opened {
                let put = store.put(&payload);
                prop_assert!(put.is_ok());
                if let Ok(digest) = put {
                    prop_assert_eq!(Some(digest.clone()), ArtifactDigest::from_bytes(&payload).ok());
                    prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(payload.clone()));

                    let ro = FileArtifactStore::open_readonly(&dir.path);
                    prop_assert_eq!(ro.get(&digest), ArtifactLookup::Available(payload.clone()));

                    // Flipping any byte breaks integrity and classifies as Invalid.
                    let mut bad = payload;
                    if let Some(first) = bad.first_mut() {
                        *first ^= tamper_byte.max(1);
                    } else {
                        bad.push(tamper_byte);
                    }
                    if fs::write(store.artifact_path(&digest), &bad).is_ok() {
                        prop_assert_eq!(
                            ro.get(&digest),
                            ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
                        );
                    }
                }
            }
        }

        #[test]
        fn dedup_put_never_returns_ok_while_directory_sync_fails(
            payload in prop::collection::vec(any::<u8>(), 0..=256),
            fail_count in 1usize..=4,
        ) {
            let dir = PropTempDir::new();
            let opened = FileArtifactStore::open(&dir.path);
            prop_assert!(opened.is_ok());
            if let Ok(mut store) = opened {
                let mut calls = 0usize;
                for attempt in 1..=fail_count {
                    let res = store.put_with_sync_dir(&payload, &mut |_| {
                        calls += 1;
                        Err(crate::event_store::StoreError::Io {
                            op: crate::StoreIoOp::SyncDirectory,
                            kind: crate::StoreIoErrorKind::Interrupted,
                        })
                    });
                    prop_assert!(res.is_err());
                    prop_assert_eq!(calls, attempt);
                }
                let recovered = store.put_with_sync_dir(&payload, &mut |_| {
                    calls += 1;
                    Ok(())
                });
                prop_assert_eq!(recovered.ok(), ArtifactDigest::from_bytes(&payload).ok());
                prop_assert_eq!(calls, fail_count + 1);
                let cached = store.put_with_sync_dir(&payload, &mut |_| {
                    calls += 1;
                    Ok(())
                });
                prop_assert_eq!(cached.ok(), ArtifactDigest::from_bytes(&payload).ok());
                prop_assert_eq!(calls, fail_count + 1);
            }
        }

        #[test]
        fn aggregate_bounds_match_verus_admission_oracle_across_payload_sequences(
            max_bytes in 4usize..=32,
            max_artifacts in 1usize..=5,
            max_total_bytes in 8u64..=96,
            payloads in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..=40), 1..=10),
        ) {
            let dir = PropTempDir::new();
            let opened =
                FileArtifactStore::open_with_limits(&dir.path, max_bytes, max_artifacts, max_total_bytes);
            prop_assert!(opened.is_ok());
            if let Ok(mut store) = opened {
                let mut seen = std::collections::BTreeSet::new();
                for payload in &payloads {
                    let digest = ArtifactDigest::from_bytes(payload).ok();
                    let is_dup = digest.as_ref().is_some_and(|d| seen.contains(d));
                    let before_files = store.stored_artifacts();
                    let before_bytes = store.stored_total_bytes();
                    let res = store.put(payload);
                    if payload.len() > max_bytes {
                        let is_too_large = matches!(
                            res,
                            Err(crate::artifact_store::ArtifactStoreError::PayloadTooLarge { .. })
                        );
                        prop_assert!(is_too_large);
                    } else if is_dup {
                        prop_assert_eq!(res.ok(), digest);
                    } else {
                        let expected_ok = super::super::check_artifact_store_admission(
                            before_files,
                            before_bytes,
                            u64::try_from(payload.len()).unwrap_or(u64::MAX),
                            u64::try_from(max_bytes).unwrap_or(u64::MAX),
                            max_artifacts,
                            max_total_bytes,
                        )
                        .is_ok();
                        prop_assert_eq!(res.is_ok(), expected_ok);
                        if let Ok(d) = res {
                            let _ = seen.insert(d);
                        }
                    }
                    prop_assert!(store.stored_artifacts() <= max_artifacts);
                    prop_assert!(store.stored_total_bytes() <= max_total_bytes);
                }
            }
        }

        #[test]
        fn temp_file_name_parser_round_trips_valid_names_and_rejects_unrelated_names(
            payload in prop::collection::vec(any::<u8>(), 0..=64),
            pid in 1u32..=u32::MAX,
            seq in any::<u64>(),
            bad_name in "[a-zA-Z0-9._-]{1,40}",
        ) {
            if let Ok(digest) = ArtifactDigest::from_bytes(&payload) {
                let valid = format!(".tmp-{}-{pid}-{seq}", digest.as_str());
                prop_assert_eq!(super::super::parse_artifact_temp_file_name(&valid), Some(pid));
            }
            if !bad_name.starts_with(".tmp-") {
                prop_assert_eq!(super::super::parse_artifact_temp_file_name(&bad_name), None);
            }
        }
    }

    mod put_sha256 {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn persists_verifies_and_detects_tampering_for_any_sha256_payload(
                payload in prop::collection::vec(any::<u8>(), 0..=128),
                tamper_byte in any::<u8>(),
            ) {
                let dir = PropTempDir::new();
                let opened = FileArtifactStore::open(&dir.path);
                prop_assert!(opened.is_ok());
                if let Ok(mut store) = opened {
                    let stored = store.put_sha256(&payload);
                    prop_assert!(stored.is_ok());
                    if let Ok(digest) = stored {
                        prop_assert_eq!(
                            Some(digest.clone()),
                            ArtifactDigest::sha256_from_bytes(&payload).ok()
                        );
                        prop_assert_eq!(
                            store.get(&digest),
                            ArtifactLookup::Available(payload.clone())
                        );
                        let mut bad = payload;
                        if let Some(first) = bad.first_mut() {
                            *first ^= tamper_byte.max(1);
                        } else {
                            bad.push(tamper_byte);
                        }
                        if fs::write(store.artifact_path(&digest), &bad).is_ok() {
                            prop_assert_eq!(
                                store.get(&digest),
                                ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
                            );
                        }
                    }
                }
            }
        }
    }

    mod put_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn round_trips_both_algorithms_with_portable_paths(
                payload in prop::collection::vec(any::<u8>(), 0..=128),
            ) {
                let dir = PropTempDir::new();
                let opened = FileArtifactStore::open(&dir.path);
                prop_assert!(opened.is_ok());
                if let Ok(mut store) = opened {
                    for alg in [DigestAlgorithm::Fnv1a128, DigestAlgorithm::Sha256] {
                        let stored = store.put_with_algorithm(alg, &payload);
                        prop_assert!(stored.is_ok());
                        if let Ok(digest) = stored {
                            prop_assert_eq!(digest.algorithm(), alg);
                            prop_assert!(digest.is_labeled());
                            prop_assert_eq!(
                                store.get(&digest),
                                ArtifactLookup::Available(payload.clone())
                            );
                        }
                    }
                }
            }
        }
    }
}
