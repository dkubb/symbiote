//! Port 2 (`ArtifactStore`) contract, availability lookup, and pure in-memory store.

use core::fmt;
use std::collections::BTreeMap;

use symbiote_kernel::DigestAlgorithm;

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

    fn put_with_computed_digest(
        &mut self,
        bytes: &[u8],
        compute: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        if bytes.len() > self.max_bytes {
            return Err(ArtifactStoreError::PayloadTooLarge {
                size: bytes.len(),
                max_bytes: self.max_bytes,
            });
        }
        compute(bytes).map_err(ArtifactStoreError::InvalidDigest).inspect(|digest| {
            let _ = self.blobs.entry(digest.clone()).or_insert_with(|| bytes.to_vec());
        })
    }

    /// Store `bytes` under an explicitly algorithm-labeled [`ArtifactDigest`]
    /// using `algorithm`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactStoreError`] when `bytes` exceeds `max_bytes` or
    /// digest construction fails.
    pub fn put_with_algorithm(
        &mut self,
        algorithm: DigestAlgorithm,
        bytes: &[u8],
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        match algorithm {
            DigestAlgorithm::Fnv1a128 => {
                self.put_with_computed_digest(bytes, ArtifactDigest::fnv1a128_from_bytes)
            }
            DigestAlgorithm::Sha256 => {
                self.put_with_computed_digest(bytes, ArtifactDigest::sha256_from_bytes)
            }
        }
    }

    /// Store `bytes` under an explicitly algorithm-labeled cryptographic
    /// SHA-256 [`ArtifactDigest`] (`sha256:<64-hex>`).
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactStoreError`] when `bytes` exceeds `max_bytes` or
    /// digest construction fails.
    pub fn put_sha256(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        self.put_with_algorithm(DigestAlgorithm::Sha256, bytes)
    }
}

impl ArtifactStore for InMemoryArtifactStore {
    fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        self.put_with_computed_digest(bytes, ArtifactDigest::from_bytes)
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
#[path = "../tests/unit/artifact_store.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/artifact_store.rs"]
mod proptests;
