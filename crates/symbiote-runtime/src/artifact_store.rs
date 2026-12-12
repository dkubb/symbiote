//! Port 2 (`ArtifactStore`) contract, availability lookup, and pure in-memory store.

use core::fmt;
use std::collections::BTreeMap;

use crate::domain::{ArtifactDigest, ArtifactDigestError, ArtifactStatus};

/// Default maximum payload byte length accepted by [`InMemoryArtifactStore`] (16 MiB).
pub const DEFAULT_MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

/// Typed error returned when an [`ArtifactStore::put`] call fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactStoreError {
    /// Payload size exceeded the store's configured byte limit.
    PayloadTooLarge {
        /// Actual payload byte length.
        size: usize,
        /// Configured maximum byte length.
        max_bytes: usize,
    },
    /// Computed content digest violated [`ArtifactDigest`] validation.
    InvalidDigest(ArtifactDigestError),
    /// Underlying artifact storage adapter failed with a diagnostic message.
    Backend(String),
}

impl fmt::Display for ArtifactStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { size, max_bytes } => {
                write!(f, "artifact payload of {size} bytes exceeds limit of {max_bytes} bytes")
            }
            Self::InvalidDigest(err) => write!(f, "invalid artifact digest: {err}"),
            Self::Backend(message) => write!(f, "artifact store backend error: {message}"),
        }
    }
}

impl core::error::Error for ArtifactStoreError {}

/// Result of looking up an artifact by [`ArtifactDigest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactLookup {
    /// Artifact bytes were found and are available.
    Available(Vec<u8>),
    /// Artifact bytes could not be returned for the classified [`ArtifactStatus`] reason.
    Unavailable(ArtifactStatus),
}

impl ArtifactLookup {
    /// Return the closed [`ArtifactStatus`] describing this lookup result.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> ArtifactStatus {
        match self {
            Self::Available(_) => ArtifactStatus::Available,
            Self::Unavailable(status) => *status,
        }
    }
}

/// Injectable content-addressed artifact storage boundary.
pub trait ArtifactStore {
    /// Store `bytes` and return its content-addressed [`ArtifactDigest`].
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactStoreError`] when `bytes` exceeds capacity or the backend fails.
    fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError>;

    /// Look up the artifact identified by `digest` under the five-state [`ArtifactStatus`] taxonomy.
    #[must_use]
    fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup;
}

/// Pure, deterministic in-memory [`ArtifactStore`] with fault-override support for tests and DST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InMemoryArtifactStore {
    blobs: BTreeMap<ArtifactDigest, Vec<u8>>,
    overrides: BTreeMap<ArtifactDigest, ArtifactStatus>,
    max_bytes: usize,
}

impl Default for InMemoryArtifactStore {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryArtifactStore {
    /// Create an empty [`InMemoryArtifactStore`] with [`DEFAULT_MAX_ARTIFACT_BYTES`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self::with_max_bytes(DEFAULT_MAX_ARTIFACT_BYTES)
    }

    /// Create an empty [`InMemoryArtifactStore`] with an explicit per-artifact byte cap.
    #[inline]
    #[must_use]
    pub const fn with_max_bytes(max_bytes: usize) -> Self {
        Self { blobs: BTreeMap::new(), overrides: BTreeMap::new(), max_bytes }
    }

    /// Return the number of stored artifact payloads.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.blobs.len()
    }

    /// Return `true` when zero artifact payloads are stored.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blobs.is_empty()
    }

    /// Override the lookup status for `digest` to simulate availability faults in tests or DST.
    ///
    /// Passing [`ArtifactStatus::Available`] clears any active override for `digest`.
    pub fn set_status_override(&mut self, digest: ArtifactDigest, status: ArtifactStatus) {
        if status.is_available() {
            let _ = self.overrides.remove(&digest);
        } else {
            let _ = self.overrides.insert(digest, status);
        }
    }

    /// Remove any active availability override for `digest`.
    pub fn clear_status_override(&mut self, digest: &ArtifactDigest) {
        let _ = self.overrides.remove(digest);
    }
}

impl ArtifactStore for InMemoryArtifactStore {
    fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        if bytes.len() > self.max_bytes {
            return Err(ArtifactStoreError::PayloadTooLarge {
                size: bytes.len(),
                max_bytes: self.max_bytes,
            });
        }
        ArtifactDigest::from_bytes(bytes).map_err(ArtifactStoreError::InvalidDigest).inspect(
            |digest| {
                let _ = self.blobs.entry(digest.clone()).or_insert_with(|| bytes.to_vec());
            },
        )
    }

    fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
        if let Some(&status) = self.overrides.get(digest) {
            return ArtifactLookup::Unavailable(status);
        }
        match self.blobs.get(digest) {
            Some(bytes) => ArtifactLookup::Available(bytes.clone()),
            None => ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
        }
    }
}

#[cfg(test)]
mod tests {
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
    }
}

#[cfg(test)]
mod proptests {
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
}
