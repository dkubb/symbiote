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
    }
}
