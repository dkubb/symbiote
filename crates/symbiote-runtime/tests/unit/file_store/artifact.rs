use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_kernel::ArtifactDigest;

use super::{
    ARTIFACTS_DIR_NAME, AdmittedArtifactUsage, ArtifactAdmissionError, FileArtifactStore,
    PidLiveness, check_artifact_store_admission, parse_artifact_temp_file_name,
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

            // 1. Write/sync failure unlinks temp file and returns Backend.
            let tmp_write = dir.path.join(".tmp-write-fail");
            let file_write =
                OpenOptions::new().write(true).create_new(true).open(&tmp_write).ok()?;
            let write_err = FileArtifactStore::publish_temp_artifact_with(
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
                write_err,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("failed to write temp artifact")
            ));
            assert!(!tmp_write.exists());

            // 2. Rename failure unlinks temp file and returns Backend.
            let tmp_rename = dir.path.join(".tmp-rename-fail");
            let file_rename =
                OpenOptions::new().write(true).create_new(true).open(&tmp_rename).ok()?;
            let rename_err = FileArtifactStore::publish_temp_artifact_with(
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
                rename_err,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("failed to publish artifact")
            ));
            assert!(!tmp_rename.exists());

            // 3. Directory sync failure propagates Backend error.
            let tmp_sync = dir.path.join(".tmp-sync-fail");
            let file_sync = OpenOptions::new().write(true).create_new(true).open(&tmp_sync).ok()?;
            let sync_err = FileArtifactStore::publish_temp_artifact_with(
                file_sync,
                &tmp_sync,
                &target,
                &dir.path,
                b"abc",
                &mut |_f, _b| Ok(()),
                &mut |src, dst| fs::rename(src, dst),
                &mut |_d| Err(crate::event_store::StoreError::Backend("sync fail".to_owned())),
            );
            assert!(matches!(
                sync_err,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("sync fail")
            ));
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
                Err(crate::event_store::StoreError::Backend("simulated dir sync outage".to_owned()))
            });
            assert!(matches!(
                first,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("simulated dir sync outage")
            ));
            assert_eq!(fail_calls, 1);
            assert!(store.artifact_path(&expected).is_file());

            // 2. Retrying put hits existing == bytes, MUST still call sync_dir and fail closed.
            let second = store.put_with_sync_dir(payload, &mut |_| {
                fail_calls += 1;
                Err(crate::event_store::StoreError::Backend("still failing sync".to_owned()))
            });
            assert!(matches!(
                second,
                Err(ArtifactStoreError::Backend(ref msg)) if msg.contains("still failing sync")
            ));
            assert_eq!(fail_calls, 2);

            // 3. Once sync_dir recovers, retry succeeds and records digest as verified-synced.
            let mut ok_calls = 0usize;
            let third = store.put_with_sync_dir(payload, &mut |_| {
                ok_calls += 1;
                Ok(())
            });
            assert_eq!(third, Ok(expected.clone()));
            assert_eq!(ok_calls, 1);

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
                assert_eq!(super::super::classify_kill_zero_output(true, ""), PidLiveness::Alive);
                assert_eq!(
                    super::super::classify_kill_zero_output(false, "kill: 99: No such process"),
                    PidLiveness::Dead
                );
                assert_eq!(
                    super::super::classify_kill_zero_output(
                        false,
                        "kill: 1: Operation not permitted"
                    ),
                    PidLiveness::Alive
                );
                assert_eq!(
                    super::super::classify_kill_zero_output(false, "unexpected error"),
                    PidLiveness::Unknown
                );
                assert_eq!(
                    super::super::probe_pid_liveness(std::process::id()),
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
            assert!(start.elapsed() < Duration::from_secs(2));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
