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

            // A directory occupying an artifact digest path reports Invalid.
            let dir_digest = ArtifactDigest::from_bytes(b"dir-occupying-slot").ok()?;
            fs::create_dir(store.artifact_path(&dir_digest)).ok()?;
            assert_eq!(
                store.get(&dir_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
