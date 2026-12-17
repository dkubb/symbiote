use super::{
    ArtifactLookup, ArtifactStore, ArtifactStoreError, DEFAULT_MAX_ARTIFACT_BYTES,
    InMemoryArtifactStore,
};
use crate::domain::{ArtifactDigest, ArtifactStatus};

mod artifact_store_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let too_large = ArtifactStoreError::PayloadTooLarge { size: 128, max_bytes: 64 };
        assert!(too_large.to_string().contains("128"));
        assert!(too_large.to_string().contains("64"));

        let backend = ArtifactStoreError::Backend("offline".to_owned());
        assert!(backend.to_string().contains("offline"));

        let invalid_err = ArtifactDigest::try_new("bad".to_owned()).err();
        let checked = invalid_err.map(|err| {
            let wrapped = ArtifactStoreError::InvalidDigest(err);
            assert_ne!(wrapped.to_string(), "");
        });
        assert_eq!(checked, Some(()));
    }
}

mod artifact_lookup {
    use super::*;

    #[test]
    fn status_matches_lookup_variant() {
        assert_eq!(ArtifactLookup::Available(vec![1, 2]).status(), ArtifactStatus::Available);
        assert_eq!(
            ArtifactLookup::Unavailable(ArtifactStatus::TransientlyUnavailable).status(),
            ArtifactStatus::TransientlyUnavailable
        );
        assert_eq!(
            ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing).status(),
            ArtifactStatus::DurablyMissing
        );
        assert_eq!(
            ArtifactLookup::Unavailable(ArtifactStatus::Invalid).status(),
            ArtifactStatus::Invalid
        );
        assert_eq!(
            ArtifactLookup::Unavailable(ArtifactStatus::Redacted).status(),
            ArtifactStatus::Redacted
        );
    }
}

mod in_memory_artifact_store {
    use super::*;

    #[test]
    fn stores_deduplicates_and_simulates_all_unavailable_statuses() {
        let mut store = InMemoryArtifactStore::default();
        assert_eq!(store, InMemoryArtifactStore::with_max_bytes(DEFAULT_MAX_ARTIFACT_BYTES));
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);

        let checked = ArtifactDigest::from_bytes(b"missing").ok().map(|missing_digest| {
            assert_eq!(
                store.get(&missing_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            );
        });
        assert_eq!(checked, Some(()));

        let stored = store.put(b"hello artifact").ok().zip(store.put(b"hello artifact").ok());
        let verified = stored.map(|(d1, d2)| {
            assert_eq!(d1, d2);
            assert!(!store.is_empty());
            assert_eq!(store.len(), 1);
            assert_eq!(store.get(&d1), ArtifactLookup::Available(b"hello artifact".to_vec()));

            for status in [
                ArtifactStatus::TransientlyUnavailable,
                ArtifactStatus::DurablyMissing,
                ArtifactStatus::Invalid,
                ArtifactStatus::Redacted,
            ] {
                store.set_status_override(d1.clone(), status);
                assert_eq!(store.get(&d1), ArtifactLookup::Unavailable(status));
            }

            store.set_status_override(d1.clone(), ArtifactStatus::Available);
            assert_eq!(store.get(&d1), ArtifactLookup::Available(b"hello artifact".to_vec()));

            store.set_status_override(d1.clone(), ArtifactStatus::Redacted);
            store.clear_status_override(&d1);
            assert_eq!(store.get(&d1), ArtifactLookup::Available(b"hello artifact".to_vec()));
        });
        assert_eq!(verified, Some(()));
    }

    #[test]
    fn rejects_payload_exceeding_max_bytes() {
        let mut bounded = InMemoryArtifactStore::with_max_bytes(4);
        assert_eq!(
            bounded.put(b"12345"),
            Err(ArtifactStoreError::PayloadTooLarge { size: 5, max_bytes: 4 })
        );
        assert!(bounded.is_empty());
        assert!(bounded.put(b"1234").is_ok());
        assert_eq!(bounded.len(), 1);
    }

    mod put_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        #[test]
        fn stores_algorithm_labeled_fnv1a128_and_sha256_artifacts_and_enforces_bounds() {
            let mut store = InMemoryArtifactStore::with_max_bytes(16);
            let fnv = store.put_with_algorithm(DigestAlgorithm::Fnv1a128, b"hello");
            let sha = store.put_with_algorithm(DigestAlgorithm::Sha256, b"hello");

            assert_eq!(
                fnv.as_ref().ok(),
                ArtifactDigest::fnv1a128_from_bytes(b"hello").ok().as_ref()
            );
            assert_eq!(
                sha.as_ref().ok(),
                ArtifactDigest::sha256_from_bytes(b"hello").ok().as_ref()
            );
            if let (Ok(fnv_d), Ok(sha_d)) = (fnv, sha) {
                assert_ne!(fnv_d, sha_d);
                assert_eq!(store.len(), 2);
                assert_eq!(store.get(&fnv_d), ArtifactLookup::Available(b"hello".to_vec()));
                assert_eq!(store.get(&sha_d), ArtifactLookup::Available(b"hello".to_vec()));
            }
            assert_eq!(
                store.put_with_algorithm(DigestAlgorithm::Sha256, &[b'z'; 17]),
                Err(ArtifactStoreError::PayloadTooLarge { size: 17, max_bytes: 16 })
            );
        }
    }

    mod put_sha256 {
        use super::*;

        #[test]
        fn stores_and_deduplicates_cryptographic_sha256_artifacts() {
            let mut store = InMemoryArtifactStore::new();
            let first = store.put_sha256(b"untrusted-plan-text");
            let second = store.put_sha256(b"untrusted-plan-text");
            assert_eq!(first, second);
            assert_eq!(
                first.as_ref().ok(),
                ArtifactDigest::sha256_from_bytes(b"untrusted-plan-text").ok().as_ref()
            );
            assert_eq!(store.len(), 1);
            if let Ok(digest) = first {
                assert!(digest.is_cryptographic());
                assert_eq!(
                    store.get(&digest),
                    ArtifactLookup::Available(b"untrusted-plan-text".to_vec())
                );
            }
        }
    }
}
