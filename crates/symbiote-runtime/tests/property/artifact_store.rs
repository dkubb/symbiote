use proptest::prelude::*;

use super::{ArtifactLookup, ArtifactStore, InMemoryArtifactStore};
use crate::domain::ArtifactStatus;

mod in_memory_artifact_store {
    use super::*;

    proptest! {
        #[test]
        fn put_then_get_round_trips_exact_bytes_and_deduplicates(
            payload in prop::collection::vec(any::<u8>(), 0..=256)
        ) {
            let mut store = InMemoryArtifactStore::new();
            let first = store.put(&payload);
            let second = store.put(&payload);
            prop_assert_eq!(first.as_ref(), second.as_ref());
            prop_assert_eq!(store.len(), 1);
            if let Ok(digest) = first {
                prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(payload));
                store.set_status_override(digest.clone(), ArtifactStatus::TransientlyUnavailable);
                prop_assert_eq!(
                    store.get(&digest),
                    ArtifactLookup::Unavailable(ArtifactStatus::TransientlyUnavailable)
                );
            }
        }
    }

    mod put_with_algorithm {
        use symbiote_kernel::{ArtifactDigest, DigestAlgorithm};

        use super::*;

        proptest! {
            #[test]
            fn stores_exact_bytes_for_both_algorithms(
                payload in prop::collection::vec(any::<u8>(), 0..=128)
            ) {
                let mut store = InMemoryArtifactStore::new();
                for alg in [DigestAlgorithm::Fnv1a128, DigestAlgorithm::Sha256] {
                    let stored = store.put_with_algorithm(alg, &payload);
                    let expected = ArtifactDigest::from_bytes_with_algorithm(alg, &payload).ok();
                    prop_assert_eq!(stored.as_ref().ok(), expected.as_ref());
                    if let Ok(digest) = stored {
                        prop_assert_eq!(digest.algorithm(), alg);
                        prop_assert!(digest.is_labeled());
                        prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(payload.clone()));
                    }
                }
            }
        }
    }

    mod put_sha256 {
        use symbiote_kernel::ArtifactDigest;

        use super::*;

        proptest! {
            #[test]
            fn round_trips_cryptographic_sha256_digests(
                payload in prop::collection::vec(any::<u8>(), 0..=128)
            ) {
                let mut store = InMemoryArtifactStore::new();
                let stored = store.put_sha256(&payload);
                let expected = ArtifactDigest::sha256_from_bytes(&payload).ok();
                prop_assert_eq!(stored.as_ref().ok(), expected.as_ref());
                if let Ok(digest) = stored {
                    prop_assert!(digest.is_cryptographic());
                    prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(payload));
                }
            }
        }
    }
}
