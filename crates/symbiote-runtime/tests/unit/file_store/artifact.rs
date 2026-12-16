use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_kernel::ArtifactDigest;

use super::{ARTIFACTS_DIR_NAME, FileArtifactStore};
use crate::artifact_store::{
    ArtifactLookup, ArtifactStore, ArtifactStoreError, DEFAULT_MAX_ARTIFACT_BYTES,
};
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
            assert_eq!(store.max_bytes(), DEFAULT_MAX_ARTIFACT_BYTES);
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
}
