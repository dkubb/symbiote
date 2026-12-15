//! Bounded, content-addressed `ProducerDescriptor` domain model and `ArtifactStore` codec.

#[cfg(feature = "serde")]
use core::fmt;
use core::fmt::Write as _;

use symbiote_atlas::{ModelName, PatternId, PatternVersion};
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError};

#[cfg(feature = "serde")]
use crate::artifact_store::ArtifactLookup;
use crate::artifact_store::{ArtifactStore, ArtifactStoreError};
#[cfg(feature = "serde")]
use crate::domain::{
    ArtifactStatus, FormatVersion, PersistedArtifactKind, UnsupportedFormatVersion,
};
#[cfg(feature = "serde")]
use crate::format_version::{FormatVersionProbeError, probe_json_format_version};

/// Validated bounded provider identifier for a [`ProducerDescriptor`].
///
/// Leading and trailing ASCII whitespace is trimmed on construction. Valid
/// values hold `1` to `64` ASCII bytes containing only lowercase letters,
/// digits, `-`, and `_`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_lowercase | ascii_digit | '-' | '_')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderName(String);

verin::verus! {
    impl ProviderName {
        /// Return the leading ASCII byte of this validated [`ProviderName`].
        ///
        /// Verus proves panic-free indexing and alphabet membership with zero
        /// preconditions.
        #[inline]
        #[must_use]
        pub fn first_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                1 <= self@.len() && self@.len() <= 64,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'a' <= #[trigger] self@[i] && self@[i] <= b'z')
                        || (b'0' <= self@[i] && self@[i] <= b'9')
                        || self@[i] == b'-'
                        || self@[i] == b'_'
                ),
                (b'a' <= out && out <= b'z')
                    || (b'0' <= out && out <= b'9')
                    || out == b'-'
                    || out == b'_',
        {
            self.as_str().as_bytes()[0]
        }
    }
}

/// Validated versioned `Pattern` reference pairing a [`PatternId`] with its exact [`PatternVersion`].
///
/// Pairing both fields in one struct eliminates unversioned or orphan-version
/// `Pattern` provenance states by construction.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ProducerPatternRef {
    /// Catalog [`PatternId`].
    pub id: PatternId,
    /// Exact [`PatternVersion`] within the catalog.
    pub version: PatternVersion,
}

impl ProducerPatternRef {
    /// Construct a versioned [`ProducerPatternRef`].
    #[inline]
    #[must_use]
    pub const fn new(id: PatternId, version: PatternVersion) -> Self {
        Self { id, version }
    }

    /// Borrow the catalog [`PatternId`].
    #[inline]
    #[must_use]
    pub const fn id(&self) -> &PatternId {
        &self.id
    }

    /// Return the exact [`PatternVersion`].
    #[inline]
    #[must_use]
    pub const fn version(&self) -> PatternVersion {
        self.version
    }
}

/// Bounded, content-addressed `ProducerDescriptor` naming the provider, optional
/// [`ModelName`], optional standing instruction policy [`ArtifactDigest`],
/// optional rendered outbound prompt [`ArtifactDigest`], and optional versioned
/// [`ProducerPatternRef`] stored in [`ArtifactStore`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProducerDescriptor {
    provider: ProviderName,
    model: Option<ModelName>,
    instruction_digest: Option<ArtifactDigest>,
    prompt_digest: Option<ArtifactDigest>,
    pattern: Option<ProducerPatternRef>,
}

impl ProducerDescriptor {
    /// Construct a [`ProducerDescriptor`] without a `Pattern` reference.
    #[inline]
    #[must_use]
    pub const fn new(
        provider: ProviderName,
        model: Option<ModelName>,
        instruction_digest: Option<ArtifactDigest>,
        prompt_digest: Option<ArtifactDigest>,
    ) -> Self {
        Self { provider, model, instruction_digest, prompt_digest, pattern: None }
    }

    /// Attach an exact versioned [`ProducerPatternRef`] to this [`ProducerDescriptor`].
    #[inline]
    #[must_use]
    pub fn with_pattern(mut self, pattern: ProducerPatternRef) -> Self {
        self.pattern = Some(pattern);
        self
    }

    /// Borrow the validated [`ProviderName`].
    #[inline]
    #[must_use]
    pub const fn provider(&self) -> &ProviderName {
        &self.provider
    }

    /// Borrow the optional canonical [`ModelName`].
    #[inline]
    #[must_use]
    pub const fn model(&self) -> Option<&ModelName> {
        self.model.as_ref()
    }

    /// Borrow the optional standing instruction policy [`ArtifactDigest`].
    #[inline]
    #[must_use]
    pub const fn instruction_digest(&self) -> Option<&ArtifactDigest> {
        self.instruction_digest.as_ref()
    }

    /// Borrow the optional rendered outbound prompt [`ArtifactDigest`].
    #[inline]
    #[must_use]
    pub const fn prompt_digest(&self) -> Option<&ArtifactDigest> {
        self.prompt_digest.as_ref()
    }

    /// Borrow the optional versioned [`ProducerPatternRef`].
    #[inline]
    #[must_use]
    pub const fn pattern(&self) -> Option<&ProducerPatternRef> {
        self.pattern.as_ref()
    }

    /// Encode this [`ProducerDescriptor`] into deterministic canonical JSON bytes
    /// carrying explicit `"format_version":2`.
    ///
    /// Every field is bounded by `verin` to strict ASCII tokens containing zero
    /// JSON escape characters, so this canonical representation is identical with
    /// or without the `serde` feature enabled.
    #[must_use]
    pub fn encode_canonical_json(&self) -> Vec<u8> {
        let mut out = String::with_capacity(256);
        let _ = write!(out, r#"{{"format_version":2,"provider":"{}""#, self.provider.as_str());
        if let Some(model) = &self.model {
            let _ = write!(out, r#","model":"{}""#, model.as_str());
        }
        if let Some(instruction_digest) = &self.instruction_digest {
            let _ = write!(out, r#","instruction_digest":"{}""#, instruction_digest.as_str());
        }
        if let Some(prompt_digest) = &self.prompt_digest {
            let _ = write!(out, r#","prompt_digest":"{}""#, prompt_digest.as_str());
        }
        if let Some(pattern) = &self.pattern {
            let _ = write!(
                out,
                r#","pattern":{{"id":"{}","version":{}}}"#,
                pattern.id.as_str(),
                pattern.version.as_inner()
            );
        }
        out.push('}');
        out.into_bytes()
    }

    /// Compute the deterministic content-addressed [`ArtifactDigest`] of this
    /// [`ProducerDescriptor`]'s canonical JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn content_digest(&self) -> Result<ArtifactDigest, ArtifactDigestError> {
        ArtifactDigest::from_bytes(&self.encode_canonical_json())
    }

    /// Persist this [`ProducerDescriptor`]'s canonical JSON bytes into `artifacts`
    /// and return its content-addressed [`ArtifactDigest`].
    ///
    /// # Errors
    ///
    /// Propagates [`ArtifactStoreError`] when `artifacts.put` fails.
    pub fn store_in<A: ArtifactStore>(
        &self,
        artifacts: &mut A,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        let bytes = self.encode_canonical_json();
        artifacts.put(&bytes)
    }
}

/// External producer provenance inputs persisted content-addressed into [`ArtifactStore`]
/// before `Coordinator` admits `Command::SubmitJob`.
///
/// Pairing the provider, optional [`ModelName`], optional standing instruction
/// policy bytes, optional rendered outbound prompt bytes, and optional versioned
/// [`ProducerPatternRef`] guarantees by construction that every `instruction_digest`
/// and `prompt_digest` recorded on [`ProducerDescriptor`] matches the exact artifact
/// bytes persisted in [`ArtifactStore`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordedProducer {
    provider: ProviderName,
    model: Option<ModelName>,
    instructions: Option<Vec<u8>>,
    prompt: Option<Vec<u8>>,
    pattern: Option<ProducerPatternRef>,
}

impl RecordedProducer {
    /// Construct a [`RecordedProducer`] without a `Pattern` reference.
    #[inline]
    #[must_use]
    pub const fn new(
        provider: ProviderName,
        model: Option<ModelName>,
        instructions: Option<Vec<u8>>,
        prompt: Option<Vec<u8>>,
    ) -> Self {
        Self { provider, model, instructions, prompt, pattern: None }
    }

    /// Attach an exact versioned [`ProducerPatternRef`] to this [`RecordedProducer`].
    #[inline]
    #[must_use]
    pub fn with_pattern(mut self, pattern: ProducerPatternRef) -> Self {
        self.pattern = Some(pattern);
        self
    }

    /// Borrow the validated [`ProviderName`].
    #[inline]
    #[must_use]
    pub const fn provider(&self) -> &ProviderName {
        &self.provider
    }

    /// Borrow the optional canonical [`ModelName`].
    #[inline]
    #[must_use]
    pub const fn model(&self) -> Option<&ModelName> {
        self.model.as_ref()
    }

    /// Borrow the optional standing instruction policy bytes.
    #[inline]
    #[must_use]
    pub fn instructions(&self) -> Option<&[u8]> {
        self.instructions.as_deref()
    }

    /// Borrow the optional rendered outbound prompt bytes.
    #[inline]
    #[must_use]
    pub fn prompt(&self) -> Option<&[u8]> {
        self.prompt.as_deref()
    }

    /// Borrow the optional versioned [`ProducerPatternRef`].
    #[inline]
    #[must_use]
    pub const fn pattern(&self) -> Option<&ProducerPatternRef> {
        self.pattern.as_ref()
    }

    /// Derive the deterministic [`ProducerDescriptor`] corresponding to these
    /// provenance inputs without mutating any [`ArtifactStore`].
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn to_descriptor(&self) -> Result<ProducerDescriptor, ArtifactDigestError> {
        let instruction_digest = match &self.instructions {
            Some(bytes) => Some(ArtifactDigest::from_bytes(bytes)?),
            None => None,
        };
        let prompt_digest = match &self.prompt {
            Some(bytes) => Some(ArtifactDigest::from_bytes(bytes)?),
            None => None,
        };
        let mut descriptor = ProducerDescriptor::new(
            self.provider.clone(),
            self.model.clone(),
            instruction_digest,
            prompt_digest,
        );
        if let Some(pattern) = &self.pattern {
            descriptor = descriptor.with_pattern(pattern.clone());
        }
        Ok(descriptor)
    }

    /// Persist optional standing instruction bytes, optional rendered outbound
    /// prompt bytes, and the resulting canonical [`ProducerDescriptor`] JSON into
    /// `artifacts` before job submission, returning the descriptor's content-addressed
    /// [`ArtifactDigest`].
    ///
    /// # Errors
    ///
    /// Propagates [`ArtifactStoreError`] if persisting instructions, prompt, or
    /// the descriptor fails.
    pub fn store_in<A: ArtifactStore>(
        &self,
        artifacts: &mut A,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        let instruction_digest = match &self.instructions {
            Some(bytes) => Some(artifacts.put(bytes)?),
            None => None,
        };
        let prompt_digest = match &self.prompt {
            Some(bytes) => Some(artifacts.put(bytes)?),
            None => None,
        };
        let mut descriptor = ProducerDescriptor::new(
            self.provider.clone(),
            self.model.clone(),
            instruction_digest,
            prompt_digest,
        );
        if let Some(pattern) = &self.pattern {
            descriptor = descriptor.with_pattern(pattern.clone());
        }
        descriptor.store_in(artifacts)
    }
}

/// Closed producer provenance classification returned by
/// [`crate::WorkerPort::producer_provenance`].
///
/// Forces every [`crate::WorkerPort`] to distinguish external producer dispatches
/// carrying durable instruction/prompt artifacts from synthetic or local steps
/// requiring no external producer descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProducerProvenance {
    /// External producer dispatch whose standing instructions, rendered prompt,
    /// and canonical [`ProducerDescriptor`] must be persisted in [`ArtifactStore`]
    /// before admitting `Command::SubmitJob`.
    Recorded(RecordedProducer),
    /// Synthetic, local, or unrouted execution with no external producer artifacts.
    Synthetic,
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProducerDescriptorWire {
    #[serde(default = "FormatVersion::legacy_v0")]
    format_version: FormatVersion,
    provider: ProviderName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<ModelName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instruction_digest: Option<ArtifactDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_digest: Option<ArtifactDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pattern: Option<ProducerPatternRef>,
}

#[cfg(feature = "serde")]
impl ProducerDescriptorWire {
    fn from_descriptor(desc: &ProducerDescriptor) -> Self {
        Self {
            format_version: FormatVersion::CURRENT,
            provider: desc.provider.clone(),
            model: desc.model.clone(),
            instruction_digest: desc.instruction_digest.clone(),
            prompt_digest: desc.prompt_digest.clone(),
            pattern: desc.pattern.clone(),
        }
    }

    fn into_descriptor(self) -> ProducerDescriptor {
        let _ = self.format_version;
        ProducerDescriptor {
            provider: self.provider,
            model: self.model,
            instruction_digest: self.instruction_digest,
            prompt_digest: self.prompt_digest,
            pattern: self.pattern,
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ProducerDescriptor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ProducerDescriptorWire::from_descriptor(self).serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ProducerDescriptor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ProducerDescriptorWire::deserialize(deserializer)?;
        Ok(wire.into_descriptor())
    }
}

/// Typed error returned when decoding a persisted [`ProducerDescriptor`] fails.
#[cfg(feature = "serde")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProducerDescriptorDecodeError {
    /// Persisted JSON declared an unsupported future [`FormatVersion`].
    UnsupportedFormatVersion(UnsupportedFormatVersion),
    /// Persisted bytes were malformed JSON or violated domain bounds.
    InvalidPayload(String),
}

#[cfg(feature = "serde")]
impl fmt::Display for ProducerDescriptorDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormatVersion(err) => write!(f, "{err}"),
            Self::InvalidPayload(detail) => {
                write!(f, "invalid producer descriptor payload: {detail}")
            }
        }
    }
}

#[cfg(feature = "serde")]
impl core::error::Error for ProducerDescriptorDecodeError {}

/// Result of resolving and verifying a [`ProducerDescriptor`] by [`ArtifactDigest`]
/// through [`ArtifactStore`].
#[cfg(feature = "serde")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProducerDescriptorLookup {
    /// Artifact bytes matched `digest`, passed `format_version` validation, and decoded cleanly.
    Available(ProducerDescriptor),
    /// Underlying [`ArtifactStore`] returned an unavailable [`ArtifactStatus`], or payload bytes
    /// failed content-address digest integrity verification (`ArtifactStatus::Invalid`).
    Unavailable(ArtifactStatus),
    /// Artifact bytes passed digest integrity verification but declared an unsupported future
    /// [`FormatVersion`] strictly greater than [`FormatVersion::CURRENT`].
    UnsupportedFormatVersion(UnsupportedFormatVersion),
    /// Artifact bytes passed digest integrity verification but failed [`ProducerDescriptor`]
    /// JSON schema or domain validation.
    InvalidPayload(String),
}

#[cfg(feature = "serde")]
impl ProducerDescriptorLookup {
    /// Return the closed five-state [`ArtifactStatus`] classification for this lookup.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> ArtifactStatus {
        match self {
            Self::Available(_) => ArtifactStatus::Available,
            Self::Unavailable(status) => *status,
            Self::UnsupportedFormatVersion(_) | Self::InvalidPayload(_) => ArtifactStatus::Invalid,
        }
    }
}

#[cfg(feature = "serde")]
impl ProducerDescriptor {
    /// Decode a [`ProducerDescriptor`] from JSON bytes after validating its explicit
    /// `format_version` discriminator (`0`, `1`, or `2`) and failing closed on unsupported future
    /// versions or unknown fields.
    ///
    /// # Errors
    ///
    /// Returns [`ProducerDescriptorDecodeError::UnsupportedFormatVersion`] for future
    /// `format_version > 2` or [`ProducerDescriptorDecodeError::InvalidPayload`] on malformed
    /// JSON, unknown fields, or invalid domain values.
    pub fn decode_json(bytes: &[u8]) -> Result<Self, ProducerDescriptorDecodeError> {
        let _format_version =
            probe_json_format_version(bytes, PersistedArtifactKind::ProducerDescriptor).map_err(
                |err| match err {
                    FormatVersionProbeError::Unsupported(unsupported) => {
                        ProducerDescriptorDecodeError::UnsupportedFormatVersion(unsupported)
                    }
                    FormatVersionProbeError::InvalidField(msg)
                    | FormatVersionProbeError::MalformedJson(msg) => {
                        ProducerDescriptorDecodeError::InvalidPayload(msg)
                    }
                },
            )?;
        serde_json::from_slice::<ProducerDescriptorWire>(bytes)
            .map(ProducerDescriptorWire::into_descriptor)
            .map_err(|err| ProducerDescriptorDecodeError::InvalidPayload(err.to_string()))
    }

    /// Resolve, integrity-verify, and decode the [`ProducerDescriptor`] addressed by `digest`
    /// from `artifacts`.
    #[must_use]
    pub fn load_from<A: ArtifactStore>(
        artifacts: &A,
        digest: &ArtifactDigest,
    ) -> ProducerDescriptorLookup {
        Self::decode_checked_lookup(artifacts.get(digest), digest)
    }

    fn decode_checked_lookup(
        lookup: ArtifactLookup,
        digest: &ArtifactDigest,
    ) -> ProducerDescriptorLookup {
        let bytes = match lookup {
            ArtifactLookup::Available(bytes) => bytes,
            ArtifactLookup::Unavailable(status) => {
                return ProducerDescriptorLookup::Unavailable(status);
            }
        };
        if ArtifactDigest::from_bytes(&bytes).ok().as_ref() != Some(digest) {
            return ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid);
        }
        match Self::decode_json(&bytes) {
            Ok(descriptor) => ProducerDescriptorLookup::Available(descriptor),
            Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(err)) => {
                ProducerDescriptorLookup::UnsupportedFormatVersion(err)
            }
            Err(ProducerDescriptorDecodeError::InvalidPayload(detail)) => {
                ProducerDescriptorLookup::InvalidPayload(detail)
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/producer.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/producer.rs"]
mod proptests;
