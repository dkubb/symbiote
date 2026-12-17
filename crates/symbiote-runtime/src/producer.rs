//! Bounded, content-addressed `ProducerDescriptor` domain model and `ArtifactStore` codec.

use core::fmt;
use core::fmt::Write as _;

use symbiote_atlas::{ModelName, PatternId, PatternVersion};
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError, DigestAlgorithm};

use crate::artifact_store::{ArtifactLookup, ArtifactStore, ArtifactStoreError};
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

    /// Return `true` when persisted `format_version` permits an [`ArtifactDigest`]
    /// with the given `is_labeled` flag.
    ///
    /// Legacy `FormatVersion::LEGACY_V0` (`0`) and `FormatVersion::V1` (`1`)
    /// predate algorithm-labeled digests and accept only unlabeled legacy
    /// 128-bit FNV-1a digests (`!is_labeled`). `FormatVersion::CURRENT` (`2`)
    /// accepts both unlabeled legacy digests and explicitly algorithm-labeled
    /// (`fnv1a128:` / `sha256:`) digests.
    #[inline]
    #[must_use]
    pub(crate) const fn format_version_allows_labeled_digest(
        format_version: FormatVersion,
        is_labeled: bool,
    ) -> (out: bool)
        ensures
            !is_labeled ==> out,
            is_labeled ==> (out <==> format_version@ == 2),
    {
        !is_labeled || format_version.as_u8() == 2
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

/// Bounded, content-addressed `ProducerDescriptor` naming the persisted
/// [`FormatVersion`], provider, optional [`ModelName`], optional standing
/// instruction policy [`ArtifactDigest`], optional rendered outbound prompt
/// [`ArtifactDigest`], and optional versioned [`ProducerPatternRef`] stored in
/// [`ArtifactStore`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProducerDescriptor {
    format_version: FormatVersion,
    provider: ProviderName,
    model: Option<ModelName>,
    instruction_digest: Option<ArtifactDigest>,
    prompt_digest: Option<ArtifactDigest>,
    pattern: Option<ProducerPatternRef>,
}

impl ProducerDescriptor {
    /// Construct a [`ProducerDescriptor`] at [`FormatVersion::CURRENT`] without
    /// a `Pattern` reference.
    #[inline]
    #[must_use]
    pub const fn new(
        provider: ProviderName,
        model: Option<ModelName>,
        instruction_digest: Option<ArtifactDigest>,
        prompt_digest: Option<ArtifactDigest>,
    ) -> Self {
        Self {
            format_version: FormatVersion::CURRENT,
            provider,
            model,
            instruction_digest,
            prompt_digest,
            pattern: None,
        }
    }

    /// Override the persisted [`FormatVersion`] of this [`ProducerDescriptor`].
    #[inline]
    #[must_use]
    pub const fn with_format_version(mut self, format_version: FormatVersion) -> Self {
        self.format_version = format_version;
        self
    }

    /// Attach an exact versioned [`ProducerPatternRef`] to this [`ProducerDescriptor`].
    #[inline]
    #[must_use]
    pub fn with_pattern(mut self, pattern: ProducerPatternRef) -> Self {
        self.pattern = Some(pattern);
        self
    }

    /// Return the persisted [`FormatVersion`] of this [`ProducerDescriptor`].
    #[inline]
    #[must_use]
    pub const fn format_version(&self) -> FormatVersion {
        self.format_version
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
    /// for an explicit [`FormatVersion`].
    ///
    /// Legacy v0 (`0`) omits `"format_version"`; v1 (`1`) and v2 (`2`) emit an
    /// explicit leading `"format_version"` field. Every field is bounded by
    /// `verin` to strict ASCII tokens containing zero JSON escape characters,
    /// so this canonical representation is identical with or without `serde`.
    #[must_use]
    pub fn encode_canonical_json_for_version(&self, format_version: FormatVersion) -> Vec<u8> {
        let mut out = String::with_capacity(256);
        if format_version.is_legacy() {
            let _ = write!(out, r#"{{"provider":"{}""#, self.provider.as_str());
        } else {
            let _ = write!(
                out,
                r#"{{"format_version":{},"provider":"{}""#,
                format_version.as_u8(),
                self.provider.as_str()
            );
        }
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

    /// Encode this [`ProducerDescriptor`] into deterministic canonical JSON bytes
    /// matching its [`Self::format_version`] (defaulting to
    /// [`FormatVersion::CURRENT`] for newly constructed descriptors).
    #[must_use]
    pub fn encode_canonical_json(&self) -> Vec<u8> {
        self.encode_canonical_json_for_version(self.format_version)
    }

    /// Compute the deterministic legacy unlabeled FNV-1a-128 [`ArtifactDigest`]
    /// of this [`ProducerDescriptor`]'s canonical JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn content_digest(&self) -> Result<ArtifactDigest, ArtifactDigestError> {
        ArtifactDigest::from_bytes(&self.encode_canonical_json())
    }

    /// Compute an explicitly algorithm-labeled [`ArtifactDigest`] of this
    /// [`ProducerDescriptor`]'s canonical JSON bytes using `algorithm`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn content_digest_with_algorithm(
        &self,
        algorithm: DigestAlgorithm,
    ) -> Result<ArtifactDigest, ArtifactDigestError> {
        ArtifactDigest::from_bytes_with_algorithm(algorithm, &self.encode_canonical_json())
    }

    /// Compute the cryptographic SHA-256 [`ArtifactDigest`] (`sha256:<64-hex>`)
    /// of this [`ProducerDescriptor`]'s canonical JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn content_digest_sha256(&self) -> Result<ArtifactDigest, ArtifactDigestError> {
        self.content_digest_with_algorithm(DigestAlgorithm::Sha256)
    }

    /// Return `true` when `digest` is permitted inside a persisted
    /// [`ProducerDescriptor`] of the given [`FormatVersion`].
    ///
    /// Legacy `FormatVersion::LEGACY_V0` (`0`) and `FormatVersion::V1` (`1`)
    /// accept only unlabeled legacy 128-bit FNV-1a digests;
    /// `FormatVersion::CURRENT` (`2`) accepts both unlabeled legacy digests
    /// and algorithm-labeled (`fnv1a128:` / `sha256:`) digests.
    #[inline]
    #[must_use]
    pub fn format_version_allows_digest(
        format_version: FormatVersion,
        digest: &ArtifactDigest,
    ) -> bool {
        format_version_allows_labeled_digest(format_version, digest.is_labeled())
    }

    fn validate_digests_for_format_version(&self) -> Result<(), ProducerDescriptorDecodeError> {
        if let Some(digest) = &self.instruction_digest
            && !Self::format_version_allows_digest(self.format_version, digest)
        {
            return Err(ProducerDescriptorDecodeError::InvalidPayload(format!(
                "instruction_digest `{digest}` requires format_version 2 (found {})",
                self.format_version.as_u8()
            )));
        }
        if let Some(digest) = &self.prompt_digest
            && !Self::format_version_allows_digest(self.format_version, digest)
        {
            return Err(ProducerDescriptorDecodeError::InvalidPayload(format!(
                "prompt_digest `{digest}` requires format_version 2 (found {})",
                self.format_version.as_u8()
            )));
        }
        Ok(())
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
/// policy bytes, required rendered outbound prompt bytes, and optional versioned
/// [`ProducerPatternRef`] guarantees by construction that every newly written
/// [`ProducerDescriptor`] records a persisted `prompt_digest` (and matching
/// `instruction_digest` when supplied) backed by exact artifact bytes in
/// [`ArtifactStore`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordedProducer {
    provider: ProviderName,
    model: Option<ModelName>,
    instructions: Option<Vec<u8>>,
    prompt: Vec<u8>,
    pattern: Option<ProducerPatternRef>,
}

impl RecordedProducer {
    /// Construct a [`RecordedProducer`] with required rendered outbound prompt
    /// bytes and no `Pattern` reference.
    #[inline]
    #[must_use]
    pub const fn new(
        provider: ProviderName,
        model: Option<ModelName>,
        instructions: Option<Vec<u8>>,
        prompt: Vec<u8>,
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

    /// Borrow the required rendered outbound prompt bytes.
    #[inline]
    #[must_use]
    pub fn prompt(&self) -> &[u8] {
        &self.prompt
    }

    /// Borrow the optional versioned [`ProducerPatternRef`].
    #[inline]
    #[must_use]
    pub const fn pattern(&self) -> Option<&ProducerPatternRef> {
        self.pattern.as_ref()
    }

    fn to_descriptor_with(
        &self,
        compute: impl Fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
    ) -> Result<ProducerDescriptor, ArtifactDigestError> {
        let instruction_digest = match &self.instructions {
            Some(bytes) => Some(compute(bytes)?),
            None => None,
        };
        let prompt_digest = Some(compute(&self.prompt)?);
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

    /// Derive the deterministic [`ProducerDescriptor`] corresponding to these
    /// provenance inputs without mutating any [`ArtifactStore`].
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn to_descriptor(&self) -> Result<ProducerDescriptor, ArtifactDigestError> {
        self.to_descriptor_with(ArtifactDigest::from_bytes)
    }

    /// Derive a [`ProducerDescriptor`] whose instruction and prompt digests are
    /// explicitly algorithm-labeled with `algorithm` without mutating any
    /// [`ArtifactStore`].
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn to_descriptor_with_algorithm(
        &self,
        algorithm: DigestAlgorithm,
    ) -> Result<ProducerDescriptor, ArtifactDigestError> {
        self.to_descriptor_with(|bytes| ArtifactDigest::from_bytes_with_algorithm(algorithm, bytes))
    }

    /// Derive a [`ProducerDescriptor`] whose instruction and prompt digests use
    /// cryptographic FIPS 180-4 SHA-256 (`sha256:<64-hex>`).
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if digest construction fails.
    pub fn to_sha256_descriptor(&self) -> Result<ProducerDescriptor, ArtifactDigestError> {
        self.to_descriptor_with_algorithm(DigestAlgorithm::Sha256)
    }

    /// Persist optional standing instruction bytes, required rendered outbound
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
        let prompt_digest = Some(artifacts.put(&self.prompt)?);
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
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T signature"
)]
const fn is_legacy_format_version(version: &FormatVersion) -> bool {
    version.is_legacy()
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProducerDescriptorWire {
    #[serde(
        default = "FormatVersion::legacy_v0",
        skip_serializing_if = "is_legacy_format_version"
    )]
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
            format_version: desc.format_version,
            provider: desc.provider.clone(),
            model: desc.model.clone(),
            instruction_digest: desc.instruction_digest.clone(),
            prompt_digest: desc.prompt_digest.clone(),
            pattern: desc.pattern.clone(),
        }
    }

    fn into_descriptor(self) -> ProducerDescriptor {
        ProducerDescriptor {
            format_version: self.format_version,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProducerDescriptorDecodeError {
    /// Persisted JSON declared an unsupported future [`FormatVersion`].
    UnsupportedFormatVersion(UnsupportedFormatVersion),
    /// Persisted bytes were malformed JSON or violated domain bounds.
    InvalidPayload(String),
}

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

impl core::error::Error for ProducerDescriptorDecodeError {}

/// Result of resolving and verifying a [`ProducerDescriptor`] by [`ArtifactDigest`]
/// through [`ArtifactStore`].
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

fn parse_canonical_quoted<'a>(
    input: &'a str,
    prefix: &str,
) -> Result<(&'a str, &'a str), ProducerDescriptorDecodeError> {
    let after_prefix = input.strip_prefix(prefix).ok_or_else(|| {
        ProducerDescriptorDecodeError::InvalidPayload(format!("expected `{prefix}`"))
    })?;
    let end = after_prefix.find('"').ok_or_else(|| {
        ProducerDescriptorDecodeError::InvalidPayload(format!(
            "unterminated string after `{prefix}`"
        ))
    })?;
    let value = &after_prefix[..end];
    if value.as_bytes().contains(&b'\\') {
        return Err(ProducerDescriptorDecodeError::InvalidPayload(
            "escape sequences are not permitted in canonical producer descriptor".to_owned(),
        ));
    }
    Ok((value, &after_prefix[end + 1..]))
}

fn parse_canonical_format_version(
    rest: &str,
) -> Result<(FormatVersion, &str), ProducerDescriptorDecodeError> {
    if let Some(after_key) = rest.strip_prefix(r#""format_version":"#) {
        let digits_end =
            after_key.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(after_key.len());
        let raw = after_key[..digits_end].parse::<u64>().map_err(|_| {
            ProducerDescriptorDecodeError::InvalidPayload(
                "format_version must be a non-negative integer".to_owned(),
            )
        })?;
        let ver =
            FormatVersion::decode_optional(PersistedArtifactKind::ProducerDescriptor, Some(raw))
                .map_err(ProducerDescriptorDecodeError::UnsupportedFormatVersion)?;
        let next = after_key[digits_end..].strip_prefix(',').ok_or_else(|| {
            ProducerDescriptorDecodeError::InvalidPayload(
                "expected `,` after format_version".to_owned(),
            )
        })?;
        Ok((ver, next))
    } else {
        Ok((FormatVersion::LEGACY_V0, rest))
    }
}

fn parse_canonical_pattern(
    rest: &str,
) -> Result<(Option<ProducerPatternRef>, &str), ProducerDescriptorDecodeError> {
    let Some(after_open) = rest.strip_prefix(r#","pattern":{"#) else {
        return Ok((None, rest));
    };
    let (id_raw, after_id) = parse_canonical_quoted(after_open, r#""id":""#)?;
    let id = PatternId::try_new(id_raw.to_owned())
        .map_err(|err| ProducerDescriptorDecodeError::InvalidPayload(err.to_string()))?;
    let after_ver_key = after_id.strip_prefix(r#","version":"#).ok_or_else(|| {
        ProducerDescriptorDecodeError::InvalidPayload(
            "expected `,\"version\":` in pattern".to_owned(),
        )
    })?;
    let digits_end =
        after_ver_key.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(after_ver_key.len());
    let ver_raw = after_ver_key[..digits_end].parse::<u16>().map_err(|_| {
        ProducerDescriptorDecodeError::InvalidPayload("invalid pattern version integer".to_owned())
    })?;
    let version = PatternVersion::try_from_u16(ver_raw).ok_or_else(|| {
        ProducerDescriptorDecodeError::InvalidPayload("pattern version must be positive".to_owned())
    })?;
    let after_close = after_ver_key[digits_end..].strip_prefix('}').ok_or_else(|| {
        ProducerDescriptorDecodeError::InvalidPayload("expected `}` closing pattern".to_owned())
    })?;
    Ok((Some(ProducerPatternRef::new(id, version)), after_close))
}

impl ProducerDescriptor {
    /// Decode a canonical JSON [`ProducerDescriptor`] without requiring `serde`.
    ///
    /// Accepts exact canonical v0 (omitted `format_version`), v1, and v2
    /// payloads, fails closed with
    /// [`ProducerDescriptorDecodeError::UnsupportedFormatVersion`] for future
    /// `format_version > 2`, and rejects non-canonical, malformed, or out-of-bounds
    /// payloads with [`ProducerDescriptorDecodeError::InvalidPayload`].
    ///
    /// # Errors
    ///
    /// Returns [`ProducerDescriptorDecodeError::UnsupportedFormatVersion`] for
    /// future `format_version > 2` or
    /// [`ProducerDescriptorDecodeError::InvalidPayload`] on malformed,
    /// non-canonical, or domain-invalid bytes.
    pub fn decode_canonical_json(bytes: &[u8]) -> Result<Self, ProducerDescriptorDecodeError> {
        let text = core::str::from_utf8(bytes)
            .map_err(|err| ProducerDescriptorDecodeError::InvalidPayload(err.to_string()))?;
        let inner = text.strip_prefix('{').and_then(|s| s.strip_suffix('}')).ok_or_else(|| {
            ProducerDescriptorDecodeError::InvalidPayload(
                "producer descriptor must be a JSON object".to_owned(),
            )
        })?;
        let (format_version, rest) = parse_canonical_format_version(inner)?;
        let (provider_raw, mut rest) = parse_canonical_quoted(rest, r#""provider":""#)?;
        let provider = ProviderName::try_new(provider_raw.to_owned())
            .map_err(|err| ProducerDescriptorDecodeError::InvalidPayload(err.to_string()))?;
        let model =
            if rest.starts_with(r#","model":""#) {
                let (raw, next) = parse_canonical_quoted(rest, r#","model":""#)?;
                rest = next;
                Some(ModelName::try_new(raw.to_owned()).map_err(|err| {
                    ProducerDescriptorDecodeError::InvalidPayload(err.to_string())
                })?)
            } else {
                None
            };
        let instruction_digest =
            if rest.starts_with(r#","instruction_digest":""#) {
                let (raw, next) = parse_canonical_quoted(rest, r#","instruction_digest":""#)?;
                rest = next;
                Some(ArtifactDigest::try_new(raw.to_owned()).map_err(|err| {
                    ProducerDescriptorDecodeError::InvalidPayload(err.to_string())
                })?)
            } else {
                None
            };
        let prompt_digest =
            if rest.starts_with(r#","prompt_digest":""#) {
                let (raw, next) = parse_canonical_quoted(rest, r#","prompt_digest":""#)?;
                rest = next;
                Some(ArtifactDigest::try_new(raw.to_owned()).map_err(|err| {
                    ProducerDescriptorDecodeError::InvalidPayload(err.to_string())
                })?)
            } else {
                None
            };
        let (pattern, rest) = parse_canonical_pattern(rest)?;
        if !rest.is_empty() {
            return Err(ProducerDescriptorDecodeError::InvalidPayload(
                "unexpected trailing tokens or unknown fields in producer descriptor".to_owned(),
            ));
        }
        let descriptor =
            Self { format_version, provider, model, instruction_digest, prompt_digest, pattern };
        descriptor.validate_digests_for_format_version()?;
        if descriptor.encode_canonical_json() != bytes {
            return Err(ProducerDescriptorDecodeError::InvalidPayload(
                "producer descriptor payload is not canonical JSON".to_owned(),
            ));
        }
        Ok(descriptor)
    }

    /// Resolve, integrity-verify, and canonically decode the [`ProducerDescriptor`]
    /// addressed by `digest` from `artifacts` without requiring `serde`.
    #[must_use]
    pub fn load_canonical_from<A: ArtifactStore + ?Sized>(
        artifacts: &A,
        digest: &ArtifactDigest,
    ) -> ProducerDescriptorLookup {
        Self::decode_checked_lookup_with(artifacts.get(digest), digest, Self::decode_canonical_json)
    }

    fn decode_checked_lookup_with(
        lookup: ArtifactLookup,
        digest: &ArtifactDigest,
        decode: fn(&[u8]) -> Result<Self, ProducerDescriptorDecodeError>,
    ) -> ProducerDescriptorLookup {
        let bytes = match lookup {
            ArtifactLookup::Available(bytes) => bytes,
            ArtifactLookup::Unavailable(status) => {
                return ProducerDescriptorLookup::Unavailable(status);
            }
        };
        if !digest.verify_bytes(&bytes) {
            return ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid);
        }
        match decode(&bytes) {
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
        let descriptor = serde_json::from_slice::<ProducerDescriptorWire>(bytes)
            .map(ProducerDescriptorWire::into_descriptor)
            .map_err(|err| ProducerDescriptorDecodeError::InvalidPayload(err.to_string()))?;
        descriptor.validate_digests_for_format_version()?;
        Ok(descriptor)
    }

    /// Resolve, integrity-verify, and decode the [`ProducerDescriptor`] addressed by `digest`
    /// from `artifacts`.
    #[must_use]
    pub fn load_from<A: ArtifactStore + ?Sized>(
        artifacts: &A,
        digest: &ArtifactDigest,
    ) -> ProducerDescriptorLookup {
        Self::decode_checked_lookup_with(artifacts.get(digest), digest, Self::decode_json)
    }
}

#[cfg(test)]
#[path = "../tests/unit/producer.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/producer.rs"]
mod proptests;
