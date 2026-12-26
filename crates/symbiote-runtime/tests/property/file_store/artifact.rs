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
        fn counters_match_reopened_store_across_mixed_puts_and_failed_directory_syncs(
            max_bytes in 4usize..=24,
            max_artifacts in 1usize..=4,
            max_total_bytes in 4u64..=64,
            payload_pool in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..=28), 2..=6),
            steps in prop::collection::vec((0usize..6, any::<bool>()), 1..=12),
        ) {
            let dir = PropTempDir::new();
            let opened =
                FileArtifactStore::open_with_limits(&dir.path, max_bytes, max_artifacts, max_total_bytes);
            prop_assert!(opened.is_ok());
            if let Ok(mut store) = opened {
                let mut on_disk = std::collections::BTreeSet::new();
                let mut synced = std::collections::BTreeSet::new();
                for (idx, fail_sync) in steps {
                    let payload = &payload_pool[idx % payload_pool.len()];
                    let digest = ArtifactDigest::from_bytes(payload).ok();
                    let was_on_disk = digest.as_ref().is_some_and(|d| on_disk.contains(d));
                    let was_synced = digest.as_ref().is_some_and(|d| synced.contains(d));
                    let before_files = store.stored_artifacts();
                    let before_bytes = store.stored_total_bytes();
                    let can_admit = super::super::check_artifact_store_admission(
                        before_files,
                        before_bytes,
                        u64::try_from(payload.len()).unwrap_or(u64::MAX),
                        u64::try_from(max_bytes).unwrap_or(u64::MAX),
                        max_artifacts,
                        max_total_bytes,
                    )
                    .is_ok();

                    let res = store.put_with_sync_dir(payload, &mut |_| {
                        if fail_sync {
                            Err(crate::event_store::StoreError::Io {
                                op: crate::StoreIoOp::SyncDirectory,
                                kind: crate::StoreIoErrorKind::TimedOut,
                            })
                        } else {
                            Ok(())
                        }
                    });

                    let expected_ok = if payload.len() > max_bytes {
                        false
                    } else if was_on_disk {
                        was_synced || !fail_sync
                    } else {
                        can_admit && !fail_sync
                    };
                    prop_assert_eq!(res.is_ok(), expected_ok);

                    if payload.len() <= max_bytes
                        && !was_on_disk
                        && can_admit
                        && let Some(d) = digest.clone()
                    {
                        let _ = on_disk.insert(d);
                    }
                    if let Ok(d) = res {
                        let _ = synced.insert(d);
                    }

                    prop_assert!(store.stored_artifacts() <= max_artifacts);
                    prop_assert!(store.stored_total_bytes() <= max_total_bytes);
                    let reopened = FileArtifactStore::open_with_limits(
                        &dir.path,
                        max_bytes,
                        max_artifacts,
                        max_total_bytes,
                    );
                    prop_assert!(reopened.is_ok());
                    if let Ok(fresh) = reopened {
                        prop_assert_eq!(store.stored_artifacts(), fresh.stored_artifacts());
                        prop_assert_eq!(store.stored_total_bytes(), fresh.stored_total_bytes());
                    }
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

    mod artifact_internal_contracts {
        use std::ffi::OsString;
        use std::fs::{self, OpenOptions};
        use std::io::{self, Read};
        use std::path::{Path, PathBuf};

        use super::*;
        use crate::artifact_store::ArtifactStoreError;
        use crate::domain::{StoreIoOp, StorePathError};
        use crate::event_store::StoreError;
        use crate::file_store::artifact::{
            AdmittedArtifactUsage, ArtifactAdmissionError, ArtifactPublishAccounting, PidLiveness,
            TempArtifactPublishOutcome, TempPublishPhase, check_artifact_directory_health_path,
            check_artifact_store_admission, liveness_from_signal_zero, open_artifact_read_dir,
            parse_artifact_temp_file_name, probe_pid_liveness_with, read_bounded_artifact_file,
            scan_directory_entries_with, scan_directory_usage, settle_artifact_publish_accounting,
            sweep_stale_temp_entries_with, sweep_stale_temp_files,
        };
        use crate::temp_id::ManualTempIdPort;

        struct BrokenReader;

        impl Read for BrokenReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken"))
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn admission_health_publish_sweep_scan_and_liveness_invariants(
                payload in prop::collection::vec(any::<u8>(), 1..=32),
                owner_raw in 1u32..=1000,
            ) {
                let dir = PropTempDir::new();
                let Some(owner_nz) = core::num::NonZeroU32::new(owner_raw) else {
                    return Err(TestCaseError::fail("non-zero owner"));
                };

                // check_artifact_store_admission covers all 4 rejection branches and Ok.
                prop_assert_eq!(
                    check_artifact_store_admission(0, 0, 10, 5, 10, 100),
                    Err(ArtifactAdmissionError::PayloadTooLarge)
                );
                prop_assert_eq!(
                    check_artifact_store_admission(10, 0, 1, 5, 10, 100),
                    Err(ArtifactAdmissionError::FileCountLimitExceeded)
                );
                prop_assert_eq!(
                    check_artifact_store_admission(0, 200, 1, 5, 10, 100),
                    Err(ArtifactAdmissionError::TotalBytesLimitExceeded)
                );
                prop_assert_eq!(
                    check_artifact_store_admission(0, 99, 2, 5, 10, 100),
                    Err(ArtifactAdmissionError::TotalBytesLimitExceeded)
                );
                prop_assert!(check_artifact_store_admission(0, 50, 5, 5, 10, 100).is_ok());

                // Constructors, accessors, read-only put refusal, and map_admission_error.
                let opened_mb = FileArtifactStore::open_with_max_bytes(&dir.path, 1024);
                prop_assert!(opened_mb.is_ok());
                if let Ok(s) = opened_mb {
                    prop_assert_eq!(s.dir(), dir.path.as_path());
                    prop_assert_eq!(s.max_bytes(), 1024);
                    prop_assert_eq!(s.max_artifacts(), FileArtifactStore::DEFAULT_MAX_ARTIFACTS);
                    prop_assert_eq!(s.max_total_bytes(), FileArtifactStore::DEFAULT_MAX_TOTAL_BYTES);
                    prop_assert!(!s.is_read_only());
                    prop_assert_eq!(s.check_directory_health(), Ok(()));
                    let _ = s.temp_id();
                    prop_assert!(
                        matches!(
                            s.map_admission_error(ArtifactAdmissionError::PayloadTooLarge, 2048),
                            ArtifactStoreError::PayloadTooLarge { size: 2048, max_bytes: 1024 }
                        ),
                        "expected PayloadTooLarge"
                    );
                    prop_assert!(matches!(
                        s.map_admission_error(ArtifactAdmissionError::FileCountLimitExceeded, 1),
                        ArtifactStoreError::Backend(_)
                    ));
                    prop_assert!(matches!(
                        s.map_admission_error(ArtifactAdmissionError::TotalBytesLimitExceeded, 1),
                        ArtifactStoreError::Backend(_)
                    ));
                }

                let mut ro = FileArtifactStore::open_readonly_with_max_bytes(&dir.path, 16);
                prop_assert!(ro.is_read_only());
                prop_assert!(matches!(ro.put(&payload), Err(ArtifactStoreError::Backend(_))));
                if let Ok(missing_dig) = ArtifactDigest::from_bytes(b"definitely-absent-artifact") {
                    prop_assert_eq!(
                        ro.get(&missing_dig),
                        ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                    );
                }
                // open_with_limits_and_temp_id fails closed on empty path (artifact.rs:502) using &PathBuf
                // to match the concrete instantiation exercised by open_with_temp_id(&dir.path, port).
                let empty_path = PathBuf::new();
                prop_assert!(
                    FileArtifactStore::open_with_limits_and_temp_id(
                        &empty_path,
                        64,
                        4,
                        256,
                        ManualTempIdPort::new(&dir.path, owner_nz),
                    )
                    .is_err()
                );

                // open_with_temp_id + temp collision + corrupted existing artifact + non-regular existing path + compute_digest Err.
                let port = ManualTempIdPort::new(&dir.path, owner_nz);
                let opened_tid = FileArtifactStore::open_with_temp_id(&dir.path, port);
                prop_assert!(opened_tid.is_ok());
                if let Ok(mut s) = opened_tid {
                    let bad_dig = s.put_with_digest_and_sync_dir(
                        &payload,
                        |_| Err(symbiote_kernel::ArtifactDigestError::UnknownAlgorithm),
                        &mut |_| Ok(()),
                    );
                    prop_assert!(matches!(bad_dig, Err(ArtifactStoreError::InvalidDigest(_))));

                    if let Ok(digest) = ArtifactDigest::from_bytes(&payload) {
                        // Pre-create expected temp file name (.tmp-<digest>-<owner>-1) to trigger create_new Err!
                        let collision = dir.path.join(format!(".tmp-{}-{owner_raw}-1", digest.storage_file_name()));
                        prop_assert!(fs::write(&collision, b"held").is_ok());
                        prop_assert!(matches!(s.put(&payload), Err(ArtifactStoreError::Backend(_))));
                        drop(fs::remove_file(&collision));

                        // Existing target file with mismatched bytes -> Backend err.
                        let target = s.artifact_path(&digest);
                        let mut wrong = payload.clone();
                        wrong[0] ^= 0xFF;
                        prop_assert!(fs::write(&target, &wrong).is_ok());
                        prop_assert!(matches!(s.put(&payload), Err(ArtifactStoreError::Backend(_))));
                        drop(fs::remove_file(&target));

                        // Existing target path is a directory -> Backend err (Invalid status).
                        prop_assert!(fs::create_dir_all(&target).is_ok());
                        prop_assert!(matches!(s.put(&payload), Err(ArtifactStoreError::Backend(_))));
                        drop(fs::remove_dir_all(&target));
                    }

                    // Replace store's dir with a regular file after open so ensure_session_dir fails in put (artifact.rs:382)!
                    let ephemeral = PropTempDir::new();
                    if let Ok(mut s_ep) = FileArtifactStore::open(&ephemeral.path) {
                        drop(fs::remove_dir_all(&ephemeral.path));
                        prop_assert!(fs::write(&ephemeral.path, b"blocker").is_ok());
                        prop_assert!(matches!(s_ep.put(&payload), Err(ArtifactStoreError::Backend(_))));
                    }
                }

                // FileArtifactStore::read_bounded_bytes & publish_temp_artifact_with error arms.
                let mut broken = BrokenReader;
                prop_assert_eq!(
                    FileArtifactStore::read_bounded_bytes(&mut broken, 64),
                    Err(ArtifactStatus::TransientlyUnavailable)
                );
                let mut too_big: &[u8] = b"0123456789";
                prop_assert_eq!(
                    FileArtifactStore::read_bounded_bytes(&mut too_big, 4),
                    Err(ArtifactStatus::Invalid)
                );

                let target_pub = dir.path.join("pub_target");
                let pub_usage = AdmittedArtifactUsage { next_files: 2, next_total_bytes: 20 };
                let Some(pub_digest) = ArtifactDigest::from_bytes(&payload).ok() else {
                    return Err(TestCaseError::fail("digest"));
                };
                let mut settle_files = 1usize;
                let mut settle_bytes = 10u64;
                let mut settle_synced = std::collections::BTreeSet::new();

                prop_assert_eq!(
                    settle_artifact_publish_accounting(
                        1,
                        10,
                        pub_usage,
                        TempPublishPhase::NotPublished,
                    ),
                    ArtifactPublishAccounting {
                        next_files: 1,
                        next_total_bytes: 10,
                        record_synced: false,
                    }
                );
                prop_assert_eq!(
                    settle_artifact_publish_accounting(
                        1,
                        10,
                        pub_usage,
                        TempPublishPhase::PublishedUnsynced,
                    ),
                    ArtifactPublishAccounting {
                        next_files: 2,
                        next_total_bytes: 20,
                        record_synced: false,
                    }
                );
                prop_assert_eq!(
                    settle_artifact_publish_accounting(
                        1,
                        10,
                        pub_usage,
                        TempPublishPhase::PublishedSynced,
                    ),
                    ArtifactPublishAccounting {
                        next_files: 2,
                        next_total_bytes: 20,
                        record_synced: true,
                    }
                );

                let tmp_w = dir.path.join("pub_w.tmp");
                if let Ok(f_w) = OpenOptions::new().create_new(true).write(true).open(&tmp_w) {
                    let res_w = FileArtifactStore::publish_temp_artifact_with(
                        f_w,
                        &tmp_w,
                        &target_pub,
                        &dir.path,
                        &payload,
                        &mut |_, _| Err(io::Error::new(io::ErrorKind::BrokenPipe, "w")),
                        &mut |_, _| Ok(()),
                        &mut |_| Ok(()),
                    );
                    prop_assert!(matches!(
                        res_w,
                        TempArtifactPublishOutcome::NotPublished(ArtifactStoreError::Backend(_))
                    ));
                    prop_assert!(
                        res_w
                            .settle(
                                pub_usage,
                                pub_digest.clone(),
                                &mut settle_files,
                                &mut settle_bytes,
                                &mut settle_synced,
                            )
                            .is_err()
                    );
                    prop_assert_eq!((settle_files, settle_bytes), (1, 10));
                    prop_assert!(settle_synced.is_empty());
                }
                let tmp_r = dir.path.join("pub_r.tmp");
                if let Ok(f_r) = OpenOptions::new().create_new(true).write(true).open(&tmp_r) {
                    let res_r = FileArtifactStore::publish_temp_artifact_with(
                        f_r,
                        &tmp_r,
                        &target_pub,
                        &dir.path,
                        &payload,
                        &mut |_, _| Ok(()),
                        &mut |_, _| Err(io::Error::new(io::ErrorKind::BrokenPipe, "r")),
                        &mut |_| Ok(()),
                    );
                    prop_assert!(matches!(
                        res_r,
                        TempArtifactPublishOutcome::NotPublished(ArtifactStoreError::Backend(_))
                    ));
                    prop_assert!(
                        res_r
                            .settle(
                                pub_usage,
                                pub_digest.clone(),
                                &mut settle_files,
                                &mut settle_bytes,
                                &mut settle_synced,
                            )
                            .is_err()
                    );
                    prop_assert_eq!((settle_files, settle_bytes), (1, 10));
                    prop_assert!(settle_synced.is_empty());
                }
                let tmp_s = dir.path.join("pub_s.tmp");
                if let Ok(f_s) = OpenOptions::new().create_new(true).write(true).open(&tmp_s) {
                    let res_s = FileArtifactStore::publish_temp_artifact_with(
                        f_s,
                        &tmp_s,
                        &target_pub,
                        &dir.path,
                        &payload,
                        &mut |_, _| Ok(()),
                        &mut |_, _| Ok(()),
                        &mut |_| Err(StoreError::LockHeld),
                    );
                    prop_assert!(matches!(
                        res_s,
                        TempArtifactPublishOutcome::PublishedUnsynced(ArtifactStoreError::Backend(_))
                    ));
                    prop_assert!(
                        res_s
                            .settle(
                                pub_usage,
                                pub_digest.clone(),
                                &mut settle_files,
                                &mut settle_bytes,
                                &mut settle_synced,
                            )
                            .is_err()
                    );
                    prop_assert_eq!((settle_files, settle_bytes), (2, 20));
                    prop_assert!(settle_synced.is_empty());
                    drop(fs::remove_file(&tmp_s));
                }
                let tmp_ok = dir.path.join("pub_ok.tmp");
                if let Ok(f_ok) = OpenOptions::new().create_new(true).write(true).open(&tmp_ok) {
                    let res_ok = FileArtifactStore::publish_temp_artifact_with(
                        f_ok,
                        &tmp_ok,
                        &target_pub,
                        &dir.path,
                        &payload,
                        &mut |_, _| Ok(()),
                        &mut |_, _| Ok(()),
                        &mut |_| Ok(()),
                    );
                    prop_assert_eq!(&res_ok, &TempArtifactPublishOutcome::PublishedSynced);
                    let mut ok_files = 1usize;
                    let mut ok_bytes = 10u64;
                    let settled = res_ok.settle(
                        pub_usage,
                        pub_digest.clone(),
                        &mut ok_files,
                        &mut ok_bytes,
                        &mut settle_synced,
                    );
                    prop_assert_eq!(settled, Ok(pub_digest.clone()));
                    prop_assert_eq!((ok_files, ok_bytes), (2, 20));
                    prop_assert!(settle_synced.contains(&pub_digest));
                    drop(fs::remove_file(&tmp_ok));
                }

                // check_artifact_directory_health_path & read_bounded_artifact_file error arms.
                prop_assert_eq!(
                    check_artifact_directory_health_path(Path::new("")),
                    Err(StoreError::InvalidPath(StorePathError::EmptyPath))
                );
                prop_assert_eq!(check_artifact_directory_health_path(&dir.path.join("absent")), Ok(()));
                let reg_file = dir.path.join("reg_file");
                prop_assert!(fs::write(&reg_file, b"abc").is_ok());
                prop_assert_eq!(
                    check_artifact_directory_health_path(&reg_file),
                    Err(StoreError::InvalidPath(StorePathError::NotADirectory))
                );
                let enotdir = reg_file.join("child");
                prop_assert!(
                    matches!(
                        check_artifact_directory_health_path(&enotdir),
                        Err(StoreError::Io { op: StoreIoOp::InspectDirectory, .. })
                    ),
                    "expected InspectDirectory on enotdir"
                );
                prop_assert_eq!(
                    read_bounded_artifact_file(&dir.path.join("missing_art"), 64),
                    Err(ArtifactStatus::DurablyMissing)
                );
                prop_assert_eq!(read_bounded_artifact_file(&dir.path, 64), Err(ArtifactStatus::Invalid));
                prop_assert_eq!(
                    read_bounded_artifact_file(&enotdir, 64),
                    Err(ArtifactStatus::TransientlyUnavailable)
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;

                    let dang = dir.path.join("dang_art");
                    prop_assert!(std::os::unix::fs::symlink(dir.path.join("nowhere"), &dang).is_ok());
                    prop_assert!(
                        matches!(
                            check_artifact_directory_health_path(&dang),
                            Err(StoreError::Io { op: StoreIoOp::InspectDirectory, .. })
                        ),
                        "expected InspectDirectory on dangling symlink"
                    );
                    prop_assert_eq!(read_bounded_artifact_file(&dang, 64), Err(ArtifactStatus::DurablyMissing));

                    // Unreadable dir hits read_dir error, unreadable-but-no-exec hits dot inspect error.
                    let no_read = dir.path.join("no_read");
                    prop_assert!(fs::create_dir_all(&no_read).is_ok());
                    if fs::set_permissions(&no_read, fs::Permissions::from_mode(0o000)).is_ok() {
                        let res_nr = check_artifact_directory_health_path(&no_read);
                        drop(fs::set_permissions(&no_read, fs::Permissions::from_mode(0o700)));
                        prop_assert!(
                            matches!(res_nr, Err(StoreError::Io { op: StoreIoOp::ReadDirectory, .. })),
                            "expected ReadDirectory on no_read"
                        );
                    }
                    let no_exec = dir.path.join("no_exec");
                    prop_assert!(fs::create_dir_all(&no_exec).is_ok());
                    if fs::set_permissions(&no_exec, fs::Permissions::from_mode(0o400)).is_ok() {
                        let res_nx = check_artifact_directory_health_path(&no_exec);
                        drop(fs::set_permissions(&no_exec, fs::Permissions::from_mode(0o700)));
                        prop_assert!(
                            matches!(res_nx, Err(StoreError::Io { op: StoreIoOp::InspectDirectory, .. })),
                            "expected InspectDirectory on no_exec"
                        );
                    }
                }

                // parse_artifact_temp_file_name covers every rejection branch.
                let valid_dig = ArtifactDigest::from_bytes(&payload)
                    .map_or_else(|_| String::new(), |d| d.storage_file_name());
                for bad in [
                    "not-tmp".to_owned(),
                    ".tmp-nodash".to_owned(),
                    ".tmp-notadigest-1-2".to_owned(),
                    format!(".tmp-{valid_dig}-noseq"),
                    format!(".tmp-{valid_dig}--2"),
                    format!(".tmp-{valid_dig}-1a-2"),
                    format!(".tmp-{valid_dig}-1-"),
                    format!(".tmp-{valid_dig}-1-2a"),
                    format!(".tmp-{valid_dig}-99999999999999999999-2"),
                    format!(".tmp-{valid_dig}-1-999999999999999999999999"),
                    format!(".tmp-{valid_dig}-0-2"),
                ] {
                    prop_assert_eq!(parse_artifact_temp_file_name(&bad), None);
                }

                // liveness_from_signal_zero & probe_pid_liveness_with (both fake /proc and kill(pid, 0) paths!).
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;

                    prop_assert_eq!(liveness_from_signal_zero(Ok(())), PidLiveness::Alive);
                    prop_assert_eq!(liveness_from_signal_zero(Err(nix::errno::Errno::EPERM)), PidLiveness::Alive);
                    prop_assert_eq!(liveness_from_signal_zero(Err(nix::errno::Errno::ESRCH)), PidLiveness::Dead);
                    prop_assert_eq!(liveness_from_signal_zero(Err(nix::errno::Errno::EINVAL)), PidLiveness::Unknown);

                    let fake_proc = dir.path.join("fake_proc");
                    let absent_proc = dir.path.join("absent_proc");
                    prop_assert!(fs::create_dir_all(&fake_proc).is_ok());
                    prop_assert!(fs::create_dir_all(fake_proc.join("42")).is_ok());
                    prop_assert_eq!(probe_pid_liveness_with(10, 10, &fake_proc), PidLiveness::Alive);
                    prop_assert_eq!(probe_pid_liveness_with(42, 10, &fake_proc), PidLiveness::Alive);
                    prop_assert_eq!(probe_pid_liveness_with(43, 10, &fake_proc), PidLiveness::Dead);
                    if fs::set_permissions(&fake_proc, fs::Permissions::from_mode(0o000)).is_ok() {
                        let res_unk = probe_pid_liveness_with(42, 10, &fake_proc);
                        drop(fs::set_permissions(&fake_proc, fs::Permissions::from_mode(0o700)));
                        prop_assert_eq!(res_unk, PidLiveness::Unknown);
                    }
                    prop_assert_eq!(probe_pid_liveness_with(0, 10, &absent_proc), PidLiveness::Unknown);
                    prop_assert_eq!(probe_pid_liveness_with(u32::MAX, 10, &absent_proc), PidLiveness::Unknown);
                    // Probe our own pid with a different self_pid so kill(pid, 0) actually executes and succeeds!
                    let real_pid = std::process::id();
                    prop_assert_eq!(
                        probe_pid_liveness_with(real_pid, real_pid.wrapping_add(1), &absent_proc),
                        PidLiveness::Alive
                    );
                }

                // open_artifact_read_dir error, sweep_stale_temp_entries_with, and scan_directory_entries_with!
                prop_assert!(
                    matches!(
                        open_artifact_read_dir(&dir.path.join("absent_dir")),
                        Err(StoreError::Io { op: StoreIoOp::ReadDirectory, .. })
                    ),
                    "expected ReadDirectory on absent dir"
                );

                let sub_dir = dir.path.join("sub_entry");
                prop_assert!(fs::create_dir_all(&sub_dir).is_ok());
                let valid_tmp_name = OsString::from(format!(".tmp-{valid_dig}-555-1"));
                let valid_tmp_name_alive = OsString::from(format!(".tmp-{valid_dig}-556-1"));

                // Sweep entry iterator error -> ReadDirectory.
                let mut err_iter = core::iter::once(Err(io::Error::new(io::ErrorKind::BrokenPipe, "rd")));
                prop_assert!(
                    matches!(
                        sweep_stale_temp_entries_with(&dir.path, &mut err_iter, &mut |p| fs::symlink_metadata(p), &mut |_| PidLiveness::Dead, &mut |_| Ok(())),
                        Err(StoreError::Io { op: StoreIoOp::ReadDirectory, .. })
                    ),
                    "expected ReadDirectory on sweep iter err"
                );

                // Sweep metadata non-NotFound error -> InspectFile.
                let mut meta_err_iter = core::iter::once(Ok((valid_tmp_name.clone(), reg_file.clone())));
                prop_assert!(
                    matches!(
                        sweep_stale_temp_entries_with(
                            &dir.path,
                            &mut meta_err_iter,
                            &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta")),
                            &mut |_| PidLiveness::Dead,
                            &mut |_| Ok(()),
                        ),
                        Err(StoreError::Io { op: StoreIoOp::InspectFile, .. })
                    ),
                    "expected InspectFile on sweep meta err"
                );

                // Sweep mixed entries: non-UTF8, non-temp, NotFound, non-file (dir), Alive, Dead+Ok, Dead+NotFound!
                let mut mixed_entries: Vec<io::Result<(OsString, PathBuf)>> = vec![
                    Ok((OsString::from("regular_name"), reg_file.clone())),
                    Ok((valid_tmp_name.clone(), dir.path.join("vanished"))),
                    Ok((valid_tmp_name.clone(), sub_dir.clone())),
                    Ok((valid_tmp_name_alive, reg_file.clone())),
                    Ok((valid_tmp_name.clone(), reg_file.clone())),
                    Ok((valid_tmp_name.clone(), reg_file.clone())),
                ];
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt as _;
                    mixed_entries.insert(0, Ok((OsString::from_vec(vec![0xFF, 0xFE]), reg_file.clone())));
                }
                let mut rm_calls = 0usize;
                let mut mixed_iter = mixed_entries.into_iter();
                let swept = sweep_stale_temp_entries_with(
                    &dir.path,
                    &mut mixed_iter,
                    &mut |p| fs::symlink_metadata(p),
                    &mut |pid| if pid == 555 { PidLiveness::Dead } else { PidLiveness::Alive },
                    &mut |_| {
                        rm_calls += 1;
                        if rm_calls == 1 {
                            Ok(())
                        } else {
                            Err(io::Error::new(io::ErrorKind::NotFound, "already gone"))
                        }
                    },
                );
                prop_assert_eq!(swept, Ok(1));

                // Sweep remove non-NotFound error -> RemoveFile.
                let mut rm_err_iter = core::iter::once(Ok((valid_tmp_name, reg_file.clone())));
                prop_assert!(
                    matches!(
                        sweep_stale_temp_entries_with(
                            &dir.path,
                            &mut rm_err_iter,
                            &mut |p| fs::symlink_metadata(p),
                            &mut |_| PidLiveness::Dead,
                            &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
                        ),
                        Err(StoreError::Io { op: StoreIoOp::RemoveFile, .. })
                    ),
                    "expected RemoveFile on sweep rm err"
                );

                // scan_directory_entries_with: entry err, NotFound, InspectFile err, file + subdir!
                let mut scan_err_iter = core::iter::once(Err(io::Error::new(io::ErrorKind::BrokenPipe, "rd")));
                prop_assert!(
                    matches!(
                        scan_directory_entries_with(&dir.path, &mut scan_err_iter, &mut |p| fs::symlink_metadata(p)),
                        Err(StoreError::Io { op: StoreIoOp::ReadDirectory, .. })
                    ),
                    "expected ReadDirectory on scan iter err"
                );
                let mut scan_meta_err = core::iter::once(Ok((OsString::from("a"), reg_file.clone())));
                prop_assert!(
                    matches!(
                        scan_directory_entries_with(
                            &dir.path,
                            &mut scan_meta_err,
                            &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "meta")),
                        ),
                        Err(StoreError::Io { op: StoreIoOp::InspectFile, .. })
                    ),
                    "expected InspectFile on scan meta err"
                );
                let mut scan_mixed = vec![
                    Ok((OsString::from("gone"), dir.path.join("vanished"))),
                    Ok((OsString::from("file"), reg_file)),
                    Ok((OsString::from("dir"), sub_dir)),
                ]
                .into_iter();
                prop_assert_eq!(
                    scan_directory_entries_with(&dir.path, &mut scan_mixed, &mut |p| fs::symlink_metadata(p)),
                    Ok((2, 3))
                );

                // Real sweep_stale_temp_files & scan_directory_usage (covering probe_pid_liveness, map_read_dir_entry,
                // symlink_metadata_path, and absent-dir open_artifact_read_dir errors at artifact.rs:759,772,813,822,833,860).
                let sweep_dir = PropTempDir::new();
                prop_assert!(fs::create_dir_all(&sweep_dir.path).is_ok());
                let self_pid = std::process::id();
                let own_tmp = sweep_dir.path.join(format!(".tmp-{valid_dig}-{self_pid}-1"));
                prop_assert!(fs::write(&own_tmp, b"live-tmp").is_ok());
                // Opening triggers sweep_stale_temp_files (keeps own live tmp) and scan_directory_usage!
                prop_assert!(FileArtifactStore::open(&sweep_dir.path).is_ok());
                prop_assert!(own_tmp.exists());
                prop_assert!(sweep_stale_temp_files(&dir.path.join("no_sweep_dir"), self_pid).is_err());
                prop_assert!(scan_directory_usage(&dir.path.join("no_scan_dir")).is_err());
            }
        }
    }
}
