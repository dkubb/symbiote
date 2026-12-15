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
}
