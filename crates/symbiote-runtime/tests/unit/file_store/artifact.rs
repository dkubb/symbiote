#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_kernel::ArtifactDigest;

use super::{
    ARTIFACTS_DIR_NAME, AdmittedArtifactUsage, ArtifactAdmissionError, ArtifactPublishAccounting,
    FileArtifactStore, PidLiveness, TempArtifactPublishOutcome, TempPublishPhase,
    check_artifact_store_admission, parse_artifact_temp_file_name, scan_directory_entries_with,
    scan_directory_usage, settle_artifact_publish_accounting, sweep_stale_temp_entries_with,
    sweep_stale_temp_files_with,
};
use crate::artifact_store::{ArtifactLookup, ArtifactStore, ArtifactStoreError};
use crate::domain::ArtifactStatus;
use crate::file_store::SessionPersistence;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-artifact-store-test-{label}-{}-{seq}", std::process::id()));
        drop(fs::remove_dir_all(&path));
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

mod file_artifact_store {
    use super::*;

    #[test]
    fn persists_deduplicates_and_verifies_content_addressed_blobs() {
        let dir = TempDir::new("roundtrip");
        let checked = (|| -> Option<()> {
            let persistence = SessionPersistence::open(&dir.path).ok()?;
            assert_eq!(persistence.artifacts_dir(), dir.path.join(ARTIFACTS_DIR_NAME));

            let mut store = persistence.open_artifact_store().ok()?;
            assert_eq!(store.dir(), persistence.artifacts_dir().as_path());
            assert_eq!(store.max_bytes(), FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES);
            assert_eq!(store.max_artifacts(), FileArtifactStore::DEFAULT_MAX_ARTIFACTS);
            assert_eq!(store.max_total_bytes(), FileArtifactStore::DEFAULT_MAX_TOTAL_BYTES);

            let custom_temp_id = crate::temp_id::ManualTempIdPort::new(
                &dir.path,
                core::num::NonZeroU32::MIN.saturating_add(50),
            )
            .with_initial_seq(12);
            let mut custom_store =
                FileArtifactStore::open_with_temp_id(&dir.path, custom_temp_id).ok()?;
            assert_eq!(crate::temp_id::TempIdPort::owner_id(custom_store.temp_id()).get(), 51);
            let custom_digest = custom_store.put(b"deterministic-temp-artifact").ok()?;
            assert_eq!(custom_store.temp_id().peek_next_seq(), 13);
            assert_eq!(
                custom_store.get(&custom_digest),
                ArtifactLookup::Available(b"deterministic-temp-artifact".to_vec())
            );
            assert_eq!(store.stored_artifacts(), 0);
            assert_eq!(store.stored_total_bytes(), 0);
            assert!(!store.is_read_only());

            let payload = br#"{"format_version":1,"provider":"codex"}"#;
            let digest = store.put(payload).ok()?;
            assert_eq!(store.put(payload), Ok(digest.clone()));
            assert!(store.artifact_path(&digest).is_file());
            assert_eq!(store.get(&digest), ArtifactLookup::Available(payload.to_vec()));

            // Read-only store reads persisted artifacts and refuses writes.
            let mut readonly = persistence.open_readonly_artifact_store();
            assert!(readonly.is_read_only());
            assert_eq!(readonly.get(&digest), ArtifactLookup::Available(payload.to_vec()));
            assert!(matches!(readonly.put(b"nope"), Err(ArtifactStoreError::Backend(_))));

            // Absent digest returns DurablyMissing.
            let missing = ArtifactDigest::from_bytes(b"absent-blob").ok()?;
            assert_eq!(
                readonly.get(&missing),
                ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn detects_tampered_oversized_directory_and_missing_root_faults() {
        let dir = TempDir::new("faults");
        let checked = (|| -> Option<()> {
            // Read-only store against non-existent directory reports DurablyMissing without creating it.
            let absent_root = dir.path.join("never_created");
            let ro_missing = FileArtifactStore::open_readonly(&absent_root);
            let probe = ArtifactDigest::from_bytes(b"probe").ok()?;
            assert_eq!(
                ro_missing.get(&probe),
                ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            );
            assert!(!absent_root.exists());

            // Bounded store rejects oversized writes.
            let mut store = FileArtifactStore::open_with_max_bytes(&dir.path, 16).ok()?;
            assert_eq!(
                store.put(&[b'x'; 17]),
                Err(ArtifactStoreError::PayloadTooLarge { size: 17, max_bytes: 16 })
            );

            // Tampering with persisted bytes fails integrity verification with Invalid,
            // and re-putting original bytes fails closed instead of ignoring corruption.
            let payload = b"good-bytes";
            let digest = store.put(payload).ok()?;
            fs::write(store.artifact_path(&digest), b"corrupted!").ok()?;
            assert_eq!(store.get(&digest), ArtifactLookup::Unavailable(ArtifactStatus::Invalid));
            assert!(matches!(store.put(payload), Err(ArtifactStoreError::Backend(_))));

            // Oversized existing file on disk reports Invalid.
            let big_digest = ArtifactDigest::from_bytes(b"oversized-on-disk").ok()?;
            fs::write(store.artifact_path(&big_digest), [b'z'; 32]).ok()?;
            assert_eq!(
                store.get(&big_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
            );

            // A directory occupying an artifact digest path reports Invalid on get and Backend on put.
            let dir_digest = ArtifactDigest::from_bytes(b"dir-slot").ok()?;
            fs::create_dir(store.artifact_path(&dir_digest)).ok()?;
            assert_eq!(
                store.get(&dir_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
            );
            assert!(matches!(
                store.put(b"dir-slot"),
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("unreadable or invalid")
            ));

            // Opening against a regular file fails ensure_session_dir.
            let file_root = dir.path.join("not-a-dir");
            fs::write(&file_root, b"x").ok()?;
            assert!(FileArtifactStore::open(&file_root).is_err());

            // Replacing an open store's root directory with a file causes put to fail closed.
            let mut doomed = FileArtifactStore::open(dir.path.join("doomed-root")).ok()?;
            fs::remove_dir_all(doomed.dir()).ok()?;
            fs::write(doomed.dir(), b"blocker").ok()?;
            assert!(matches!(doomed.put(b"payload"), Err(ArtifactStoreError::Backend(_))));

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn publish_temp_artifact_with_cleans_up_on_write_rename_and_sync_errors() {
        use std::fs::OpenOptions;
        use std::io;

        let dir = TempDir::new("publish-errors");
        let checked = (|| -> Option<()> {
            fs::create_dir_all(&dir.path).ok()?;
            let target = dir.path.join("target-blob");

            // 1. Write/sync failure unlinks temp file and returns NotPublished.
            let tmp_write = dir.path.join(".tmp-write-fail");
            let file_write =
                OpenOptions::new().write(true).create_new(true).open(&tmp_write).ok()?;
            let write_outcome = FileArtifactStore::publish_temp_artifact_with(
                file_write,
                &tmp_write,
                &target,
                &dir.path,
                b"abc",
                &mut |_f, _b| Err(io::Error::other("simulated write failure")),
                &mut |src, dst| fs::rename(src, dst),
                &mut |_d| Ok(()),
            );
            assert!(matches!(
                write_outcome,
                TempArtifactPublishOutcome::NotPublished(ArtifactStoreError::Backend(ref msg))
                    if msg.contains("failed to write temp artifact")
            ));
            assert!(!tmp_write.exists());

            // 2. Rename failure unlinks temp file and returns NotPublished.
            let tmp_rename = dir.path.join(".tmp-rename-fail");
            let file_rename =
                OpenOptions::new().write(true).create_new(true).open(&tmp_rename).ok()?;
            let rename_outcome = FileArtifactStore::publish_temp_artifact_with(
                file_rename,
                &tmp_rename,
                &target,
                &dir.path,
                b"abc",
                &mut |_f, _b| Ok(()),
                &mut |_src, _dst| Err(io::Error::other("simulated rename failure")),
                &mut |_d| Ok(()),
            );
            assert!(matches!(
                rename_outcome,
                TempArtifactPublishOutcome::NotPublished(ArtifactStoreError::Backend(ref msg))
                    if msg.contains("failed to publish artifact")
            ));
            assert!(!tmp_rename.exists());

            // 3. Directory sync failure returns PublishedUnsynced.
            let tmp_sync = dir.path.join(".tmp-sync-fail");
            let file_sync = OpenOptions::new().write(true).create_new(true).open(&tmp_sync).ok()?;
            let sync_outcome = FileArtifactStore::publish_temp_artifact_with(
                file_sync,
                &tmp_sync,
                &target,
                &dir.path,
                b"abc",
                &mut |_f, _b| Ok(()),
                &mut |src, dst| fs::rename(src, dst),
                &mut |_d| {
                    Err(crate::event_store::StoreError::Io {
                        op: crate::StoreIoOp::SyncDirectory,
                        kind: crate::StoreIoErrorKind::Interrupted,
                    })
                },
            );
            assert!(matches!(
                sync_outcome,
                TempArtifactPublishOutcome::PublishedUnsynced(ArtifactStoreError::Backend(ref msg))
                    if msg.contains("sync_directory")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn settle_artifact_publish_accounting_handles_all_three_publish_phases() {
        use std::collections::BTreeSet;
        use std::fs::OpenOptions;

        let dir = TempDir::new("publish-accounting");
        let checked = (|| -> Option<()> {
            fs::create_dir_all(&dir.path).ok()?;
            let digest = ArtifactDigest::from_bytes(b"abc").ok()?;
            let usage = AdmittedArtifactUsage { next_files: 3, next_total_bytes: 13 };
            let mut files = 2usize;
            let mut total_bytes = 10u64;
            let mut synced = BTreeSet::new();

            let not_published = TempArtifactPublishOutcome::NotPublished(
                ArtifactStoreError::Backend("write failed".to_owned()),
            )
            .settle(usage, digest.clone(), &mut files, &mut total_bytes, &mut synced);
            assert!(not_published.is_err());
            assert_eq!((files, total_bytes, synced.is_empty()), (2, 10, true));

            let published_unsynced = TempArtifactPublishOutcome::PublishedUnsynced(
                ArtifactStoreError::Backend("sync_directory failed".to_owned()),
            )
            .settle(usage, digest.clone(), &mut files, &mut total_bytes, &mut synced);
            assert!(published_unsynced.is_err());
            assert_eq!((files, total_bytes, synced.is_empty()), (3, 13, true));

            let target_ok = dir.path.join("target-blob-ok");
            let tmp_ok = dir.path.join(".tmp-ok");
            let file_ok = OpenOptions::new().write(true).create_new(true).open(&tmp_ok).ok()?;
            let ok_outcome = FileArtifactStore::publish_temp_artifact_with(
                file_ok,
                &tmp_ok,
                &target_ok,
                &dir.path,
                b"abc",
                &mut |_f, _b| Ok(()),
                &mut |src, dst| fs::rename(src, dst),
                &mut |_d| Ok(()),
            );
            assert_eq!(ok_outcome, TempArtifactPublishOutcome::PublishedSynced);
            let mut ok_files = 2usize;
            let mut ok_bytes = 10u64;
            let settled_ok =
                ok_outcome.settle(usage, digest.clone(), &mut ok_files, &mut ok_bytes, &mut synced);
            assert_eq!(settled_ok, Ok(digest.clone()));
            assert_eq!((ok_files, ok_bytes, synced.contains(&digest)), (3, 13, true));

            assert_eq!(
                settle_artifact_publish_accounting(2, 10, usage, TempPublishPhase::NotPublished),
                ArtifactPublishAccounting {
                    next_files: 2,
                    next_total_bytes: 10,
                    record_synced: false,
                }
            );
            assert_eq!(
                settle_artifact_publish_accounting(
                    2,
                    10,
                    usage,
                    TempPublishPhase::PublishedUnsynced,
                ),
                ArtifactPublishAccounting {
                    next_files: 3,
                    next_total_bytes: 13,
                    record_synced: false,
                }
            );
            assert_eq!(
                settle_artifact_publish_accounting(2, 10, usage, TempPublishPhase::PublishedSynced),
                ArtifactPublishAccounting {
                    next_files: 3,
                    next_total_bytes: 13,
                    record_synced: true,
                }
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn reports_transiently_unavailable_for_unreadable_file_and_fails_put_in_readonly_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new("unix-perms");
        let checked = (|| -> Option<()> {
            let mut store = FileArtifactStore::open(&dir.path).ok()?;
            let digest = store.put(b"secret").ok()?;
            let blob_path = store.artifact_path(&digest);

            // Chmod 0o000 triggers PermissionDenied (!= NotFound) -> TransientlyUnavailable.
            fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o000)).ok()?;
            let lookup = store.get(&digest);
            fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o600)).ok()?;
            assert_eq!(lookup, ArtifactLookup::Unavailable(ArtifactStatus::TransientlyUnavailable));

            // Read-only directory triggers temp file creation error on put.
            fs::set_permissions(&dir.path, fs::Permissions::from_mode(0o500)).ok()?;
            let put_res = store.put(b"new-blob-fails-create");
            fs::set_permissions(&dir.path, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(matches!(
                put_res,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("failed to create temp artifact")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn dedup_hit_syncs_directory_after_prior_sync_failure_and_caches_verified_digest() {
        let dir = TempDir::new("dedup-sync-durability");
        let checked = (|| -> Option<()> {
            let mut store = FileArtifactStore::open(&dir.path).ok()?;
            let payload = b"durable-dedup-payload";
            let expected = ArtifactDigest::from_bytes(payload).ok()?;

            // 1. First write renames blob into place, then simulated sync_dir fails.
            let mut fail_calls = 0usize;
            let first = store.put_with_sync_dir(payload, &mut |_| {
                fail_calls += 1;
                Err(crate::event_store::StoreError::Io {
                    op: crate::StoreIoOp::SyncDirectory,
                    kind: crate::StoreIoErrorKind::TimedOut,
                })
            });
            assert!(matches!(
                first,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("timed_out")
            ));
            assert_eq!(fail_calls, 1);
            assert!(store.artifact_path(&expected).is_file());
            assert_eq!(store.stored_artifacts(), 1);
            assert_eq!(store.stored_total_bytes(), u64::try_from(payload.len()).ok()?);

            // 2. Retrying put hits existing == bytes, MUST still call sync_dir and fail closed.
            let second = store.put_with_sync_dir(payload, &mut |_| {
                fail_calls += 1;
                Err(crate::event_store::StoreError::Io {
                    op: crate::StoreIoOp::SyncDirectory,
                    kind: crate::StoreIoErrorKind::Interrupted,
                })
            });
            assert!(matches!(
                second,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("interrupted")
            ));
            assert_eq!(fail_calls, 2);
            assert_eq!(store.stored_artifacts(), 1);
            assert_eq!(store.stored_total_bytes(), u64::try_from(payload.len()).ok()?);

            // 3. Once sync_dir recovers, retry succeeds and records digest as verified-synced.
            let mut ok_calls = 0usize;
            let third = store.put_with_sync_dir(payload, &mut |_| {
                ok_calls += 1;
                Ok(())
            });
            assert_eq!(third, Ok(expected.clone()));
            assert_eq!(ok_calls, 1);
            assert_eq!(store.stored_artifacts(), 1);
            assert_eq!(store.stored_total_bytes(), u64::try_from(payload.len()).ok()?);

            // 4. Subsequent dedup hit on the same handle skips redundant directory fsync.
            let fourth = store.put_with_sync_dir(payload, &mut |_| {
                ok_calls += 1;
                Ok(())
            });
            assert_eq!(fourth, Ok(expected.clone()));
            assert_eq!(ok_calls, 1);

            // 5. A freshly reopened handle does not assume unsynced pre-existing entries are synced.
            let mut reopened = FileArtifactStore::open(&dir.path).ok()?;
            let mut reopen_sync_calls = 0usize;
            let fifth = reopened.put_with_sync_dir(payload, &mut |_| {
                reopen_sync_calls += 1;
                Ok(())
            });
            assert_eq!(fifth, Ok(expected));
            assert_eq!(reopen_sync_calls, 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Put blobs of one byte while every directory sync fails, then once more each while syncs
    /// work. Gives the number of blobs on disk, or `None` when the set-up fails.
    fn blobs_after_failed_syncs(
        label: &str,
        max_artifacts: usize,
        max_total_bytes: u64,
    ) -> Option<usize> {
        let dir = TempDir::new(label);
        let mut store =
            FileArtifactStore::open_with_limits(&dir.path, 8, max_artifacts, max_total_bytes)
                .ok()?;
        for blob in [b"a", b"b", b"c"] {
            // A refusal at the limit is correct, so the results do not matter here.
            drop(store.put_with_sync_dir(blob, &mut |_| {
                Err(crate::event_store::StoreError::Io {
                    op: crate::StoreIoOp::SyncDirectory,
                    kind: crate::StoreIoErrorKind::TimedOut,
                })
            }));
            drop(store.put_with_sync_dir(blob, &mut |_| Ok(())));
        }
        fs::read_dir(&dir.path).ok().map(Iterator::count)
    }

    /// A blob whose directory sync failed is on disk, so it must count toward the file limit.
    #[test]
    fn a_failed_directory_sync_does_not_let_the_store_pass_its_file_limit() {
        let blobs = blobs_after_failed_syncs("file-limit-sync", 1, 100);
        assert!(blobs.is_some(), "set-up failed");
        assert_eq!(blobs, Some(1), "more blobs than the file limit");
    }

    /// The same blob must count toward the limit on total bytes.
    #[test]
    fn a_failed_directory_sync_does_not_let_the_store_pass_its_byte_limit() {
        let blobs = blobs_after_failed_syncs("byte-limit-sync", 100, 1);
        assert!(blobs.is_some(), "set-up failed");
        assert_eq!(blobs, Some(1), "more bytes than the total limit");
    }

    #[test]
    fn check_directory_health_accepts_absent_or_valid_dir_and_rejects_empty_or_file() {
        let dir = TempDir::new("dir-health");
        let checked = (|| -> Option<()> {
            // Empty path fails closed.
            let empty_store = FileArtifactStore::open_readonly("");
            assert!(empty_store.check_directory_health().is_err());

            // Absent directory is healthy and never created.
            let absent_path = dir.path.join("absent-artifacts");
            let absent_store = FileArtifactStore::open_readonly(&absent_path);
            assert!(absent_store.check_directory_health().is_ok());
            assert!(!absent_path.exists());

            // Valid directory is healthy.
            fs::create_dir_all(&dir.path).ok()?;
            let ok_dir = dir.path.join("valid-artifacts");
            fs::create_dir(&ok_dir).ok()?;
            assert!(FileArtifactStore::open_readonly(&ok_dir).check_directory_health().is_ok());

            // Regular file occupying artifacts path fails closed.
            let file_path = dir.path.join("file-artifacts");
            fs::write(&file_path, b"not a directory").ok()?;
            assert!(FileArtifactStore::open_readonly(&file_path).check_directory_health().is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn check_directory_health_rejects_dangling_symlink_and_unreadable_or_unsearchable_dirs() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = TempDir::new("dir-health-unix");
        let checked = (|| -> Option<()> {
            fs::create_dir_all(&dir.path).ok()?;

            // Dangling symlink fails closed.
            let dangling = dir.path.join("dangling-artifacts");
            symlink(dir.path.join("missing-target"), &dangling).ok()?;
            assert!(FileArtifactStore::open_readonly(&dangling).check_directory_health().is_err());

            // Symlink to regular file fails closed.
            let target_file = dir.path.join("target-file");
            fs::write(&target_file, b"blob").ok()?;
            let link_to_file = dir.path.join("link-to-file");
            symlink(&target_file, &link_to_file).ok()?;
            assert!(
                FileArtifactStore::open_readonly(&link_to_file).check_directory_health().is_err()
            );

            // Unreadable (0o000) directory fails closed.
            let no_perm = dir.path.join("no-perm-dir");
            fs::create_dir(&no_perm).ok()?;
            fs::set_permissions(&no_perm, fs::Permissions::from_mode(0o000)).ok()?;
            let res_000 = FileArtifactStore::open_readonly(&no_perm).check_directory_health();
            fs::set_permissions(&no_perm, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(res_000.is_err());

            // Read-only without execute (0o400) directory fails traversal check.
            let no_exec = dir.path.join("no-exec-dir");
            fs::create_dir(&no_exec).ok()?;
            fs::set_permissions(&no_exec, fs::Permissions::from_mode(0o400)).ok()?;
            let res_400 = FileArtifactStore::open_readonly(&no_exec).check_directory_health();
            fs::set_permissions(&no_exec, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(res_400.is_err());

            // Unsearchable parent makes symlink_metadata fail with PermissionDenied.
            let locked_parent = dir.path.join("locked-parent");
            let child = locked_parent.join("artifacts");
            fs::create_dir_all(&child).ok()?;
            fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).ok()?;
            let res_parent = FileArtifactStore::open_readonly(&child).check_directory_health();
            fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(res_parent.is_err());

            // Read + execute (0o500) directory passes read-only health check.
            let ro_dir = dir.path.join("ro-dir");
            fs::create_dir(&ro_dir).ok()?;
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).ok()?;
            let res_500 = FileArtifactStore::open_readonly(&ro_dir).check_directory_health();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(res_500.is_ok());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_calibrated_per_artifact_file_count_and_total_byte_bounds() {
        let dir = TempDir::new("aggregate-bounds");
        let checked = (|| -> Option<()> {
            // 1. Calibrated default per-artifact cap is 256 KiB.
            assert_eq!(FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES, 256 * 1024);
            assert_eq!(FileArtifactStore::DEFAULT_MAX_ARTIFACTS, 65_536);
            assert_eq!(FileArtifactStore::DEFAULT_MAX_TOTAL_BYTES, 128 * 1024 * 1024);

            // 2. Direct Verus-verified admission checks cover every rejection branch and overflow safety.
            assert_eq!(
                check_artifact_store_admission(0, 0, 17, 16, 4, 64),
                Err(ArtifactAdmissionError::PayloadTooLarge)
            );
            assert_eq!(
                check_artifact_store_admission(4, 10, 4, 16, 4, 64),
                Err(ArtifactAdmissionError::FileCountLimitExceeded)
            );
            assert_eq!(
                check_artifact_store_admission(1, 65, 1, 16, 4, 64),
                Err(ArtifactAdmissionError::TotalBytesLimitExceeded)
            );
            assert_eq!(
                check_artifact_store_admission(1, u64::MAX - 2, 10, 16, 4, u64::MAX),
                Err(ArtifactAdmissionError::TotalBytesLimitExceeded)
            );
            assert_eq!(
                check_artifact_store_admission(1, 10, 6, 16, 4, 16),
                Ok(AdmittedArtifactUsage { next_files: 2, next_total_bytes: 16 })
            );

            // 3. Aggregate file-count ceiling rejects fresh writes while permitting dedup hits.
            let count_dir = dir.path.join("count-cap");
            let mut count_store =
                FileArtifactStore::open_with_limits(&count_dir, 64, 2, 1024).ok()?;
            let d1 = count_store.put(b"alpha").ok()?;
            let d2 = count_store.put(b"bravo").ok()?;
            assert_eq!(count_store.stored_artifacts(), 2);
            assert_eq!(count_store.stored_total_bytes(), 10);
            // Dedup hit still succeeds at exact file-count cap.
            assert_eq!(count_store.put(b"alpha"), Ok(d1.clone()));
            assert_eq!(count_store.put(b"bravo"), Ok(d2));
            // Third distinct artifact fails closed without writing a file.
            assert!(matches!(
                count_store.put(b"charlie"),
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("maximum 2 files")
            ));
            assert_eq!(count_store.stored_artifacts(), 2);

            // Reopening rescans existing files and still enforces the count cap.
            let mut reopened_count =
                FileArtifactStore::open_with_limits(&count_dir, 64, 2, 1024).ok()?;
            assert_eq!(reopened_count.stored_artifacts(), 2);
            assert_eq!(reopened_count.stored_total_bytes(), 10);
            assert_eq!(reopened_count.put(b"alpha"), Ok(d1));
            assert!(matches!(
                reopened_count.put(b"delta"),
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("maximum 2 files")
            ));

            // 4. Aggregate total-byte ceiling rejects fresh writes exceeding remaining bytes.
            let byte_dir = dir.path.join("byte-cap");
            let mut byte_store = FileArtifactStore::open_with_limits(&byte_dir, 16, 10, 12).ok()?;
            let b1 = byte_store.put(b"12345678").ok()?;
            assert_eq!(byte_store.stored_total_bytes(), 8);
            assert!(matches!(
                byte_store.put(b"12345"),
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("maximum 12 total bytes")
            ));
            assert!(byte_store.put(b"1234").is_ok());
            assert_eq!(byte_store.stored_total_bytes(), 12);
            assert_eq!(byte_store.put(b"12345678"), Ok(b1));
            assert!(matches!(
                byte_store.put(b"x"),
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("maximum 12 total bytes")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn parses_temp_file_names_strictly_and_sweeps_only_dead_regular_temp_files() {
        let dir = TempDir::new("sweep-temp-files");
        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::from_bytes(b"temp-target").ok()?;
            let hex = digest.as_str();

            let sha_digest = ArtifactDigest::sha256_from_bytes(b"temp-target").ok()?;
            let sha_file = sha_digest.storage_file_name();
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{sha_file}-42-7")), Some(42));
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}-42-7")), Some(42));
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}-0-0")), None);
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}-42-7-extra")), None);
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}-+42-7")), None);
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}--7")), None);
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}-42-")), None);
            assert_eq!(parse_artifact_temp_file_name(".tmp-short-42-0"), None);
            assert_eq!(parse_artifact_temp_file_name("README"), None);
            assert_eq!(parse_artifact_temp_file_name(hex), None);

            #[cfg(unix)]
            {
                use nix::errno::Errno;

                for (sent, expected) in [
                    (Ok(()), PidLiveness::Alive),
                    (Err(Errno::EPERM), PidLiveness::Alive),
                    (Err(Errno::ESRCH), PidLiveness::Dead),
                    (Err(Errno::EINVAL), PidLiveness::Unknown),
                ] {
                    assert_eq!(super::super::liveness_from_signal_zero(sent), expected, "{sent:?}");
                }
                assert_eq!(
                    super::super::probe_pid_liveness(std::process::id(), std::process::id()),
                    PidLiveness::Alive
                );
            }

            fs::create_dir_all(&dir.path).ok()?;
            let dead_tmp = dir.path.join(format!(".tmp-{hex}-11111-0"));
            let alive_tmp = dir.path.join(format!(".tmp-{hex}-22222-0"));
            let unknown_tmp = dir.path.join(format!(".tmp-{hex}-33333-0"));
            let dir_tmp = dir.path.join(format!(".tmp-{hex}-11111-1"));
            let unrelated = dir.path.join(".tmp-unrelated");
            let real_artifact = dir.path.join(hex);
            fs::write(&dead_tmp, b"partial-crash").ok()?;
            fs::write(&alive_tmp, b"in-flight").ok()?;
            fs::write(&unknown_tmp, b"unknown-owner").ok()?;
            fs::create_dir(&dir_tmp).ok()?;
            fs::write(&unrelated, b"keep-me").ok()?;
            fs::write(&real_artifact, b"temp-target").ok()?;

            #[cfg(unix)]
            let (symlink_tmp, symlink_target) = {
                let target = dir.path.join("outside-target");
                let link = dir.path.join(format!(".tmp-{hex}-11111-2"));
                fs::write(&target, b"precious").ok()?;
                std::os::unix::fs::symlink(&target, &link).ok()?;
                (link, target)
            };

            let swept = sweep_stale_temp_files_with(
                &dir.path,
                &mut |pid| match pid {
                    11111 => PidLiveness::Dead,
                    22222 => PidLiveness::Alive,
                    _ => PidLiveness::Unknown,
                },
                &mut |p| fs::remove_file(p),
            )
            .ok()?;
            assert_eq!(swept, 1);
            assert!(!dead_tmp.exists());
            assert!(alive_tmp.is_file());
            assert!(unknown_tmp.is_file());
            assert!(dir_tmp.is_dir());
            assert!(unrelated.is_file());
            assert!(real_artifact.is_file());
            #[cfg(unix)]
            {
                assert!(fs::symlink_metadata(&symlink_tmp).is_ok());
                assert_eq!(fs::read(&symlink_target).ok().as_deref(), Some(b"precious".as_slice()));
            }

            // NotFound race during unlink is tolerated; real unlink error fails closed.
            let race_tmp = dir.path.join(format!(".tmp-{hex}-11111-9"));
            fs::write(&race_tmp, b"race").ok()?;
            assert_eq!(
                sweep_stale_temp_files_with(&dir.path, &mut |_| PidLiveness::Dead, &mut |_| Err(
                    std::io::Error::new(std::io::ErrorKind::NotFound, "raced")
                ),)
                .ok(),
                Some(0)
            );
            assert!(
                sweep_stale_temp_files_with(&dir.path, &mut |_| PidLiveness::Dead, &mut |_| Err(
                    std::io::Error::other("simulated unlink failure")
                ),)
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_symlink_to_fifo_and_toctou_nonblocking_fifo_without_blocking() {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::time::{Duration, Instant};

        use crate::file_store::platform::{
            OpenReadOnlyRegularError, open_readonly_nonblocking_verified,
            open_readonly_regular_file,
        };

        let dir = TempDir::new("fifo-nonblocking");
        let checked = (|| -> Option<()> {
            let store = FileArtifactStore::open(&dir.path).ok()?;
            let digest = ArtifactDigest::from_bytes(b"fifo-blob").ok()?;
            let fifo_path = store.artifact_path(&digest);
            let status = Command::new("mkfifo").arg(&fifo_path).status().ok()?;
            assert!(status.success());

            let start = Instant::now();
            assert_eq!(store.get(&digest), ArtifactLookup::Unavailable(ArtifactStatus::Invalid));
            assert!(matches!(
                open_readonly_regular_file(&fifo_path),
                Err(OpenReadOnlyRegularError::NonRegular)
            ));
            // Directly exercise the post-open O_NONBLOCK + fstat TOCTOU guard against the FIFO.
            assert!(matches!(
                open_readonly_nonblocking_verified(&fifo_path),
                Err(OpenReadOnlyRegularError::NonRegular)
            ));

            // Symlink pointing to a FIFO must also fail closed immediately.
            let link_digest = ArtifactDigest::from_bytes(b"symlink-to-fifo").ok()?;
            let link_path = store.artifact_path(&link_digest);
            symlink(&fifo_path, &link_path).ok()?;
            assert_eq!(
                store.get(&link_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
            );

            // Dangling symlink maps cleanly to DurablyMissing on ArtifactStore.
            let dangling_digest = ArtifactDigest::from_bytes(b"dangling-artifact").ok()?;
            let dangling_path = store.artifact_path(&dangling_digest);
            symlink(dir.path.join("no-such-target"), &dangling_path).ok()?;
            assert_eq!(
                store.get(&dangling_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            );

            // Nonexistent path passed directly to the post-open nonblocking guard maps to NotFound.
            assert!(matches!(
                open_readonly_nonblocking_verified(&dir.path.join("never-existed")),
                Err(OpenReadOnlyRegularError::NotFound)
            ));

            // Valid symlink to a regular file resolves cleanly through open_readonly_regular_file.
            let real_file = dir.path.join("real-regular-target");
            fs::write(&real_file, b"regular-target").ok()?;
            let link_to_regular = dir.path.join("link-to-regular");
            symlink(&real_file, &link_to_regular).ok()?;
            assert!(open_readonly_regular_file(&link_to_regular).is_ok());

            // Symlink loop makes metadata resolution fail with a non-NotFound IO error (ELOOP).
            let loop_a = dir.path.join("symlink-loop-a");
            let loop_b = dir.path.join("symlink-loop-b");
            symlink(&loop_b, &loop_a).ok()?;
            symlink(&loop_a, &loop_b).ok()?;
            assert!(matches!(
                open_readonly_regular_file(&loop_a),
                Err(OpenReadOnlyRegularError::Io(_))
            ));

            assert!(start.elapsed() < Duration::from_secs(2));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn maps_admission_errors_and_handles_temp_name_read_and_liveness_faults() {
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("simulated read fault"))
            }
        }

        let dir = TempDir::new("helper-edge-cases");
        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::from_bytes(b"temp-overflow").ok()?;
            let hex = digest.as_str();
            assert_eq!(parse_artifact_temp_file_name(&format!(".tmp-{hex}-42")), None);
            assert_eq!(
                parse_artifact_temp_file_name(&format!(".tmp-{hex}-99999999999999-0")),
                None
            );
            assert_eq!(
                parse_artifact_temp_file_name(&format!(".tmp-{hex}-42-99999999999999999999999999")),
                None
            );

            let store = FileArtifactStore::open_with_limits(&dir.path, 16, 2, 32).ok()?;
            assert_eq!(
                store.map_admission_error(ArtifactAdmissionError::PayloadTooLarge, 17),
                ArtifactStoreError::PayloadTooLarge { size: 17, max_bytes: 16 }
            );
            assert!(matches!(
                store.map_admission_error(ArtifactAdmissionError::FileCountLimitExceeded, 4),
                ArtifactStoreError::Backend(ref msg) if msg.contains("maximum 2 files")
            ));
            assert!(matches!(
                store.map_admission_error(ArtifactAdmissionError::TotalBytesLimitExceeded, 4),
                ArtifactStoreError::Backend(ref msg) if msg.contains("maximum 32 total bytes")
            ));

            assert_eq!(
                FileArtifactStore::read_bounded_bytes(&mut FailingReader, 16),
                Err(ArtifactStatus::TransientlyUnavailable)
            );

            // Missing directory fails both sweep and directory usage scan cleanly.
            let missing_dir = dir.path.join("missing-dir");
            assert!(
                sweep_stale_temp_files_with(&missing_dir, &mut |_| PidLiveness::Dead, &mut |p| {
                    fs::remove_file(p)
                },)
                .is_err()
            );
            assert!(scan_directory_usage(&missing_dir).is_err());

            // Probe PID liveness across fake `/proc` and signal-0 syscall fallback on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                let fake_proc = dir.path.join("fake-proc");
                fs::create_dir(&fake_proc).ok()?;
                fs::create_dir(fake_proc.join("1234")).ok()?;
                let missing_proc = dir.path.join("no-proc-dir");

                assert_eq!(
                    super::super::probe_pid_liveness_with(1234, 9999, &fake_proc),
                    PidLiveness::Alive
                );
                assert_eq!(
                    super::super::probe_pid_liveness_with(5678, 9999, &fake_proc),
                    PidLiveness::Dead
                );
                fs::set_permissions(&fake_proc, fs::Permissions::from_mode(0o000)).ok()?;
                let denied_probe = super::super::probe_pid_liveness_with(5678, 9999, &fake_proc);
                fs::set_permissions(&fake_proc, fs::Permissions::from_mode(0o700)).ok()?;
                assert_eq!(denied_probe, PidLiveness::Unknown);

                assert_eq!(
                    super::super::probe_pid_liveness_with(std::process::id(), 0, &missing_proc),
                    PidLiveness::Alive
                );
                let mut ended =
                    std::process::Command::new("/bin/sh").args(["-c", ":"]).spawn().ok()?;
                let ended_pid = ended.id();
                let started = std::time::Instant::now();
                while ended.try_wait().ok()?.is_none() {
                    if started.elapsed() > std::time::Duration::from_secs(20) {
                        drop(ended.kill());
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                assert_eq!(
                    super::super::probe_pid_liveness_with(ended_pid, 0, &missing_proc),
                    PidLiveness::Dead
                );
                for non_single_pid in [0, 1u32 << 31, u32::MAX] {
                    assert_eq!(
                        super::super::probe_pid_liveness_with(non_single_pid, 1, &missing_proc),
                        PidLiveness::Unknown
                    );
                }
            }

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn handles_entry_and_metadata_io_faults_during_sweep_and_scan() {
        let dir = TempDir::new("entry-metadata-faults");
        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::from_bytes(b"entry-faults").ok()?;
            let hex = digest.as_str();
            let tmp_name = OsString::from(format!(".tmp-{hex}-11111-0"));
            let tmp_path = dir.path.join(&tmp_name);

            // Sweep entry iterator IO error fails closed.
            let mut err_entries =
                vec![Err(io::Error::other("read_dir entry io error"))].into_iter();
            assert!(
                sweep_stale_temp_entries_with(
                    &dir.path,
                    &mut err_entries,
                    &mut |p| fs::symlink_metadata(p),
                    &mut |_| PidLiveness::Dead,
                    &mut |p| fs::remove_file(p),
                )
                .is_err()
            );

            // Non-UTF-8 entry is skipped on Unix, and NotFound metadata race is skipped cleanly.
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt as _;
                let bad_utf8 = OsString::from_vec(vec![0xFF, b't', b'm', b'p']);
                let mut skip_entries = vec![
                    Ok((bad_utf8, dir.path.join("non-utf8"))),
                    Ok((tmp_name.clone(), tmp_path.clone())),
                ]
                .into_iter();
                assert_eq!(
                    sweep_stale_temp_entries_with(
                        &dir.path,
                        &mut skip_entries,
                        &mut |_| Err(io::Error::new(io::ErrorKind::NotFound, "raced away")),
                        &mut |_| PidLiveness::Dead,
                        &mut |p| fs::remove_file(p),
                    )
                    .ok(),
                    Some(0)
                );
            }

            // Non-NotFound metadata error during sweep fails closed.
            let mut meta_err_entries = vec![Ok((tmp_name, tmp_path.clone()))].into_iter();
            assert!(
                sweep_stale_temp_entries_with(
                    &dir.path,
                    &mut meta_err_entries,
                    &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                    &mut |_| PidLiveness::Dead,
                    &mut |p| fs::remove_file(p),
                )
                .is_err()
            );

            // Scan entry iterator IO error, NotFound race, and non-NotFound metadata error.
            let mut scan_err_entries =
                vec![Err(io::Error::other("scan read_dir entry io error"))].into_iter();
            assert!(
                scan_directory_entries_with(&dir.path, &mut scan_err_entries, &mut |p| {
                    fs::symlink_metadata(p)
                },)
                .is_err()
            );
            let mut scan_not_found =
                vec![Ok((OsString::from("raced"), tmp_path.clone()))].into_iter();
            assert_eq!(
                scan_directory_entries_with(&dir.path, &mut scan_not_found, &mut |_| Err(
                    io::Error::new(io::ErrorKind::NotFound, "raced away")
                ))
                .ok(),
                Some((0, 0))
            );
            let mut scan_meta_err = vec![Ok((OsString::from("denied"), tmp_path))].into_iter();
            assert!(
                scan_directory_entries_with(&dir.path, &mut scan_meta_err, &mut |_| Err(
                    io::Error::new(io::ErrorKind::PermissionDenied, "denied")
                ))
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod put_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        #[test]
        fn persists_portable_filenames_and_verifies_both_algorithms() {
            let dir = TempDir::new("put-with-algorithm");
            let checked = (|| -> Option<()> {
                let mut store = FileArtifactStore::open(&dir.path).ok()?;
                let payload = b"untrusted-plan-and-provider-payload";

                let fnv = store.put_with_algorithm(DigestAlgorithm::Fnv1a128, payload).ok()?;
                let sha = store.put_with_algorithm(DigestAlgorithm::Sha256, payload).ok()?;
                assert_eq!(fnv.algorithm(), DigestAlgorithm::Fnv1a128);
                assert_eq!(sha.algorithm(), DigestAlgorithm::Sha256);
                assert!(fnv.is_labeled());
                assert!(sha.is_labeled());

                let fnv_path = store.artifact_path(&fnv);
                let sha_path = store.artifact_path(&sha);
                assert!(fnv_path.is_file());
                assert!(sha_path.is_file());
                assert!(fnv_path.file_name()?.to_str()?.starts_with("fnv1a128_"));
                assert!(sha_path.file_name()?.to_str()?.starts_with("sha256_"));
                assert!(!sha_path.file_name()?.to_str()?.contains(':'));

                assert_eq!(store.get(&fnv), ArtifactLookup::Available(payload.to_vec()));
                assert_eq!(store.get(&sha), ArtifactLookup::Available(payload.to_vec()));

                // Tampering with a SHA-256 artifact fails closed with Invalid.
                fs::write(&sha_path, b"tampered-sha256-payload").ok()?;
                assert_eq!(store.get(&sha), ArtifactLookup::Unavailable(ArtifactStatus::Invalid));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod put_sha256 {
        use super::*;

        #[test]
        fn stores_deduplicates_and_verifies_sha256_blobs_on_disk() {
            let dir = TempDir::new("put-sha256");
            let checked = (|| -> Option<()> {
                let mut store = FileArtifactStore::open(&dir.path).ok()?;
                let payload = b"cryptographic-prompt-artifact";
                let first = store.put_sha256(payload).ok()?;
                let second = store.put_sha256(payload).ok()?;
                assert_eq!(first, second);
                assert_eq!(Some(first.clone()), ArtifactDigest::sha256_from_bytes(payload).ok());
                assert_eq!(store.stored_artifacts(), 1);
                assert_eq!(store.get(&first), ArtifactLookup::Available(payload.to_vec()));

                let ro = FileArtifactStore::open_readonly(&dir.path);
                assert_eq!(ro.get(&first), ArtifactLookup::Available(payload.to_vec()));

                let bad_digest = store.put_with_digest_and_sync_dir(
                    b"invalid-digest-check",
                    |_| Err(symbiote_kernel::ArtifactDigestError::InvalidHex),
                    &mut |_| Ok(()),
                );
                assert_eq!(
                    bad_digest,
                    Err(ArtifactStoreError::InvalidDigest(
                        symbiote_kernel::ArtifactDigestError::InvalidHex
                    ))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}
